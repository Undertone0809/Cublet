import { useEffect, useRef, useState } from "react";
import { Bug, Check, CircleCheck, CircleHelp, Copy, Gauge, ImagePlus, Lightbulb, MessageSquare, RefreshCw, X } from "lucide-react";
import { AnimatedSegmentedControl } from "./ui/animated-segmented-control";
import { Button } from "./ui/button";
import { Checkbox } from "./ui/checkbox";
import { Dialog, DialogBody, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "./ui/dialog";
import { Input } from "./ui/input";
import { formatDateTime, type Locale } from "../lib/i18n";
import { formatBytes } from "../lib/utils";
import {
  clearFeedbackImages, feedbackStatusLabel, getFeedbackEnvironment, listFeedback,
  pickFeedbackImages, removeFeedbackImage, stageFeedbackImage, submitFeedback,
  type FeedbackCategory, type FeedbackContext, type FeedbackImage, type FeedbackList, type FeedbackResult,
} from "../lib/feedback";
import "../feedback-dialog.css";

const categories = {
  bug: { zh: "问题", en: "Bug", icon: Bug },
  feature: { zh: "建议", en: "Feature", icon: Lightbulb },
  usage: { zh: "咨询", en: "Question", icon: CircleHelp },
  performance: { zh: "性能", en: "Performance", icon: Gauge },
  other: { zh: "其他", en: "Other", icon: MessageSquare },
};
const pageSize = 20;
const maxImages = 5;
const translate = (locale: Locale) => (zh: string, en: string) => locale === "zh" ? zh : en;

function TicketId({ id, locale }: { id: string; locale: Locale }) {
  const tr = translate(locale);
  const [state, setState] = useState<"idle" | "copied" | "error">("idle");
  useEffect(() => {
    if (state === "idle") return;
    const timer = setTimeout(() => setState("idle"), 2500);
    return () => clearTimeout(timer);
  }, [state]);
  const label = tr("复制完整反馈编号", "Copy full ticket ID");
  return (
    <Button variant="ghost" size="sm" className="feedback-id" aria-label={label + " #" + id.slice(0, 8)} title={label}
      onClick={async () => {
        try { await navigator.clipboard.writeText(id); setState("copied"); }
        catch { setState("error"); }
      }}>
      <span aria-live="polite">{state === "copied" ? tr("已复制", "Copied") : state === "error" ? tr("复制失败", "Copy failed") : "#" + id.slice(0, 8)}</span>
      {state === "copied" ? <Check /> : <Copy />}
    </Button>
  );
}

function FeedbackHistory({ locale }: { locale: Locale }) {
  const tr = translate(locale);
  const [page, setPage] = useState({ offset: 0 });
  const [result, setResult] = useState<FeedbackList | null>(null);
  const [error, setError] = useState(false);
  useEffect(() => {
    let active = true;
    setResult(null);
    setError(false);
    listFeedback(pageSize, page.offset).then(data => {
      if (active) setResult(data);
    }).catch(() => { if (active) setError(true); });
    return () => { active = false; };
  }, [page]);
  return (
    <DialogBody className="feedback-history">
      <div className="feedback-line">
        <span>{tr("此设备提交的反馈", "Feedback from this device")}</span>
        <Button variant="ghost" disabled={!result && !error} onClick={() => setPage({ offset: 0 })}>
          <RefreshCw />{tr("刷新", "Refresh")}
        </Button>
      </div>
      {error ? (
        <div className="feedback-state" role="alert">
          {tr("暂时无法读取反馈记录。", "Couldn’t load your feedback.")}
          <Button variant="outline" onClick={() => setPage({ ...page })}>{tr("重试", "Retry")}</Button>
        </div>
      ) : !result ? (
        <div className="feedback-state" role="status">{tr("正在读取…", "Loading…")}</div>
      ) : (
        <>
          {!result.items.length && <div className="feedback-state"><MessageSquare />{tr("还没有反馈记录", "No feedback yet")}</div>}
          {result.items.map(ticket => (
            <article key={ticket.id} className="feedback-ticket">
              <strong>{ticket.title}</strong>
              <span className="feedback-badge" data-status={ticket.status}>{feedbackStatusLabel(ticket.status, locale)}</span>
              <span>{categories[ticket.category]?.[locale] ?? categories.other[locale]} · {formatDateTime(ticket.created_at, locale)}</span>
              <TicketId id={ticket.id} locale={locale} />
            </article>
          ))}
          {(page.offset > 0 || result.total > pageSize) && <div className="feedback-line">
            <Button variant="outline" disabled={!page.offset} onClick={() => setPage({ offset: page.offset - pageSize })}>{tr("上一页", "Previous")}</Button>
            <Button variant="outline" disabled={page.offset + pageSize >= result.total} onClick={() => setPage({ offset: page.offset + pageSize })}>{tr("下一页", "Next")}</Button>
          </div>}
        </>
      )}
    </DialogBody>
  );
}

function fileBase64(file: File) {
  return new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result).split(",")[1]);
    reader.onerror = () => reject(new Error("unreadable"));
    reader.readAsDataURL(file);
  });
}

export function FeedbackDialog({ context, onClose }: { context: FeedbackContext; onClose: () => void }) {
  const { locale } = context;
  const tr = translate(locale);
  const [tab, setTab] = useState<"submit" | "history">("submit");
  const [category, setCategory] = useState<FeedbackCategory>("bug");
  const [description, setDescription] = useState("");
  const [contact, setContact] = useState("");
  const [includeDeviceInfo, setIncludeDeviceInfo] = useState(true);
  const [environment, setEnvironment] = useState<Record<string, string> | null>(null);
  const [images, setImages] = useState<FeedbackImage[]>([]);
  const [imageError, setImageError] = useState("");
  const [staging, setStaging] = useState(false);
  const [sending, setSending] = useState(false);
  const [sendError, setSendError] = useState(false);
  const [result, setResult] = useState<FeedbackResult | null>(null);
  const pendingSubmission = useRef<{ payloadKey: string; requestId: string } | null>(null);
  const confirmation = useRef<HTMLElement>(null);
  const busy = useRef(false);
  const locked = sending || staging;
  const history = tr("我的反馈", "My feedback");

  useEffect(() => { if (result) confirmation.current?.focus(); }, [result]);

  function editDraft() {
    setSendError(false);
  }

  useEffect(() => {
    let active = true;
    getFeedbackEnvironment(context).then(info => { if (active) setEnvironment(info); })
      .catch(() => { if (active) { setEnvironment({}); setIncludeDeviceInfo(false); } });
    return () => { active = false; void clearFeedbackImages().catch(() => {}); };
  }, [context]);

  function imageMessage(error: unknown) {
    const message = String(error);
    if (message.endsWith("oversize")) return tr("每张图片不能超过 10 MiB。", "Each image must be 10 MiB or smaller.");
    if (message.endsWith("limit")) return tr("最多添加 5 张截图。", "You can add up to 5 screenshots.");
    if (message.endsWith("unsupported")) return tr("仅支持 PNG、JPEG、WebP 和 GIF 图片。", "Only PNG, JPEG, WebP and GIF images are supported.");
    return tr("无法读取图片，请重新选择。", "Couldn’t read the image. Choose it again.");
  }

  async function changeImages(action: () => Promise<void>) {
    if (busy.current) return;
    busy.current = true;
    setStaging(true);
    setImageError("");
    try { await action(); }
    catch (error) { setImageError(imageMessage(error)); }
    finally { busy.current = false; setStaging(false); }
  }

  function addImages(files?: File[]) {
    void changeImages(async () => {
      if (!files) {
        const { items, rejected } = await pickFeedbackImages();
        setImages(previous => [...previous, ...items]);
        setImageError([...new Set(rejected.map(item => imageMessage(item.error)))].join(" "));
        return;
      }
      const errors = new Set<string>();
      let count = images.length;
      for (const file of files) {
        if (count >= maxImages) { errors.add(imageMessage("limit")); break; }
        if (file.size > 10 * 1024 * 1024) { errors.add(imageMessage("oversize")); continue; }
        try {
          const item = await stageFeedbackImage(file.name, await fileBase64(file));
          setImages(previous => [...previous, item]);
          count++;
        } catch (error) { errors.add(imageMessage(error)); }
      }
      setImageError([...errors].join(" "));
    });
  }

  async function send() {
    if (busy.current || !description.trim()) return;
    busy.current = true;
    setSending(true);
    setSendError(false);
    try {
      const payloadKey = JSON.stringify({
        category,
        description: description.trim(),
        contact: contact.trim(),
        includeDeviceInfo,
      });
      if (pendingSubmission.current?.payloadKey !== payloadKey) {
        pendingSubmission.current = { payloadKey, requestId: crypto.randomUUID() };
      }
      const response = await submitFeedback({
        requestId: pendingSubmission.current.requestId, category, description, contact, includeDeviceInfo, context,
        attachmentIds: images.map(image => image.id),
      });
      pendingSubmission.current = null;
      setResult(response);
      setImages([]);
      void clearFeedbackImages().catch(() => {});
    } catch { setSendError(true); }
    finally { busy.current = false; setSending(false); }
  }

  function reset() {
    pendingSubmission.current = null;
    setDescription("");
    setContact("");
    setImageError("");
    setCategory("bug");
    setResult(null);
  }

  const failed = result?.failedAttachments ?? [];
  const previewUnavailable = environment && !Object.keys(environment).length;
  return (
    <Dialog open onOpenChange={(open, details) => {
      if (busy.current) details.cancel();
      else if (!open) onClose();
    }}>
      <DialogContent className="feedback-dialog" closeLabel={tr("关闭", "Close")} showCloseButton={!locked}
        onDragOver={event => { if (event.dataTransfer.types.includes("Files")) event.preventDefault(); }}
        onDrop={event => {
          event.preventDefault();
          if (tab === "submit" && !result && event.dataTransfer.files.length) addImages(Array.from(event.dataTransfer.files));
        }}
        onPaste={event => {
          if (tab === "submit" && !result && event.clipboardData.files.length) {
            event.preventDefault();
            addImages(Array.from(event.clipboardData.files));
          }
        }}>
        <DialogHeader>
          <DialogTitle>{tr("反馈", "Feedback")}</DialogTitle>
          <AnimatedSegmentedControl ariaLabel={tr("反馈页面", "Feedback page")} value={tab} onValueChange={setTab}
            items={[{ value: "submit", label: tr("提交反馈", "Submit"), disabled: locked }, { value: "history", label: history, disabled: locked }]} />
        </DialogHeader>
        {tab === "history" ? <FeedbackHistory locale={locale} /> : result ? (
          <DialogBody className="feedback-state" role="status">
            <CircleCheck size={36} />
            <strong ref={confirmation} tabIndex={-1}>{tr("反馈已提交", "Feedback submitted")}</strong>
            <TicketId id={result.ticket.id} locale={locale} />
            {failed.length > 0 && <p className="feedback-warning">
              {tr(`已上传 ${result.uploadedCount} 张截图，以下 ${failed.length} 张上传失败：`,
                `${result.uploadedCount} of ${result.uploadedCount + failed.length} screenshots uploaded. Failed to upload: `)}
              {failed.map(item => item.fileName).join(locale === "zh" ? "、" : ", ")}
            </p>}
            <div className="feedback-actions">
              <Button variant="outline" onClick={reset}>{tr("继续提交", "Send another")}</Button>
              <Button onClick={() => setTab("history")}>{history}</Button>
            </div>
          </DialogBody>
        ) : (
          <>
            <DialogBody className="feedback-form">
              <div className="feedback-line">
                <span>{tr("反馈类型", "Category")}</span>
                <AnimatedSegmentedControl<FeedbackCategory> ariaLabel={tr("反馈类型", "Category")} value={category} onValueChange={next => { editDraft(); setCategory(next); }}
                  items={Object.entries(categories).map(([value, item]) => ({
                    value: value as FeedbackCategory, label: item[locale], icon: <item.icon />, disabled: sending,
                  }))} />
              </div>
              <div>
                <div className="feedback-line">
                  <label htmlFor="feedback-description">{tr("反馈内容", "Description")}</label>
                  <small>{description.length} / 20000</small>
                </div>
                <textarea id="feedback-description" required maxLength={20000} disabled={sending}
                  value={description} onChange={event => { editDraft(); setDescription(event.target.value); }}
                  placeholder={tr("请描述遇到的问题或想法，可以用 ⌘V 粘贴截图。", "Describe what happened or share an idea. Paste screenshots with ⌘V.")} />
              </div>
              <div>
                <div className="feedback-line">
                  <Button variant="outline" disabled={locked || images.length >= maxImages} onClick={() => addImages()}>
                    <ImagePlus />{tr("添加截图", "Add screenshots")}
                  </Button>
                  <small>{tr("可选，也可拖入图片", "Optional · Drop images here")} · {images.length}/5 · {tr("每张 ≤ 10 MiB", "Up to 10 MiB each")}</small>
                </div>
                {images.length > 0 && <div className="feedback-images">
                  {images.map(image => <figure key={image.id}>
                    <img src={image.previewDataUrl} alt={image.fileName} title={image.fileName} />
                    <Button size="icon-xs" variant="outline" disabled={locked} aria-label={tr("移除 ", "Remove ") + image.fileName}
                      onClick={() => void changeImages(async () => {
                        await removeFeedbackImage(image.id);
                        setImages(previous => previous.filter(item => item.id !== image.id));
                      })}><X /></Button>
                    <figcaption>{formatBytes(image.size)}</figcaption>
                  </figure>)}
                </div>}
                {imageError && <p role="alert">{imageError}</p>}
              </div>
              <div className="feedback-contact">
                <label htmlFor="feedback-contact">{tr("联系方式", "Contact")} <small>{tr("（可选）", "(optional)")}</small></label>
                <Input id="feedback-contact" value={contact} onChange={event => { editDraft(); setContact(event.target.value); }}
                  disabled={sending} maxLength={500} placeholder={tr("邮箱、X 或其他账号", "Email, X or another handle")} />
              </div>
              <div className="feedback-privacy">
                <label><Checkbox checked={includeDeviceInfo} disabled={sending || !!previewUnavailable} onCheckedChange={next => { editDraft(); setIncludeDeviceInfo(next); }} />
                  {tr("附带基础设备信息", "Include basic device info")}
                </label>
                <small>{tr("设备信息不包含本地路径、文件名或扫描数据。", "Device info excludes local paths, file names, and scan data.")}</small>
                <details>
                  <summary>{tr("查看字段", "View fields")}</summary>
                  {previewUnavailable ? <p>{tr("无法预览，不会附带设备信息。", "Preview unavailable. Device info will be omitted.")}</p>
                    : !includeDeviceInfo ? <p>{tr("本次不会附带设备信息。", "No device info will be sent.")}</p>
                    : !environment ? <p>{tr("正在读取…", "Loading…")}</p>
                    : <dl>{Object.entries(environment).map(([key, value]) => <div key={key}><dt>{key}</dt><dd>{value}</dd></div>)}</dl>}
                </details>
              </div>
            </DialogBody>
            <DialogFooter>
              {sendError && <span role="alert">{tr("未能确认提交结果，请重试。", "Couldn’t confirm submission. Please retry.")}</span>}
              <Button disabled={locked || !description.trim() || (includeDeviceInfo && !environment)} onClick={() => void send()}>
                {sending ? tr("正在提交…", "Sending…") : sendError ? tr("重试", "Retry") : tr("提交反馈", "Send feedback")}
              </Button>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}
