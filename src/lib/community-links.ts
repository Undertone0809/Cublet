import { diskInvoke } from "./disk-api";

export type CommunityLinkTarget = "issues" | "x" | "github";

export const openCommunityLink = (target: CommunityLinkTarget) =>
  diskInvoke<{ opened: boolean }>("open_community_link", { target });
