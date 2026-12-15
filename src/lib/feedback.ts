import { diskInvoke } from "./disk-api";
import type { DesktopPage } from "../components/DesktopShell";
import type { Locale } from "./i18n";
import type { DiskPermissionInfo } from "./permissions";
import type { Theme } from "./theme";

export type FeedbackContext = {
  locale: Locale;
  theme: Theme;
  view: DesktopPage;
  permissionStatus: DiskPermissionInfo["status"];
  source: "settings" | "sidebar";
};

export type FeedbackCategory = "bug" | "feature" | "usage" | "performance" | "other";
export type FeedbackImage = {
  id: string;
  fileName: string;
  size: number;
  contentType: string;
  previewDataUrl: string;
};
type ImageError = { fileName?: string; error: string };
const statuses = {
  submitted: { zh: "已提交", en: "Submitted" },
  in_progress: { zh: "处理中", en: "In progress" },
  resolved: { zh: "已解决", en: "Resolved" },
  closed: { zh: "已关闭", en: "Closed" },
};
export type FeedbackTicket = {
  id: string;
  title: string;
  category: FeedbackCategory;
  status: keyof typeof statuses;
  created_at: string | number;
};
export function feedbackStatusLabel(status: FeedbackTicket["status"], locale: Locale) {
  return statuses[status]?.[locale] ?? (locale === "zh" ? "未知" : "Unknown");
}
export type FeedbackResult = {
  ticket: FeedbackTicket;
  uploadedCount: number;
  failedAttachments: (ImageError & { id: string; fileName: string })[];
};
export type FeedbackList = { items: FeedbackTicket[]; total: number };

export const getFeedbackEnvironment = (context: FeedbackContext) =>
  diskInvoke<Record<string, string>>("feedback_get_environment", context);
export const pickFeedbackImages = () =>
  diskInvoke<{ items: FeedbackImage[]; rejected: ImageError[] }>("feedback_pick_images");
export const stageFeedbackImage = (fileName: string, bytesBase64: string) =>
  diskInvoke<FeedbackImage>("feedback_stage_image", { fileName, bytesBase64 });
export const removeFeedbackImage = (id: string) => diskInvoke<boolean>("feedback_remove_image", { id });
export const clearFeedbackImages = () => diskInvoke<void>("feedback_clear_images");
export const submitFeedback = (draft: {
  requestId: string;
  category: FeedbackCategory;
  title?: string;
  description: string;
  contact: string;
  includeDeviceInfo: boolean;
  context: FeedbackContext;
  attachmentIds: string[];
}) => diskInvoke<FeedbackResult>("feedback_submit", draft);
export const listFeedback = (limit: number, offset: number) =>
  diskInvoke<FeedbackList>("feedback_list", { limit, offset });
