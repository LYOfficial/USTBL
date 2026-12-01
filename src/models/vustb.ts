export interface VustbProfile {
  id: string;
  name: string;
  selected: boolean;
}

export interface VustbProgression {
  experience: number;
  level: number;
  maxLevel: number;
  maxExperience: number;
  levelStartExperience: number;
  nextLevelExperience: number;
  experienceIntoLevel: number;
  experienceForNextLevel: number;
  isMaxLevel: boolean;
  checkinDays: number;
  playTimeSeconds: number;
}

export interface VustbAccount {
  subject: string;
  username: string;
  avatarUrl: string;
  userGroup: string;
  modpackPublishEnabled?: boolean;
  pixelPoints: number;
  shellPoints: number;
  profiles: VustbProfile[];
  progression: VustbProgression;
  lastCheckin: string | null;
  playerId: string;
}

// Groups allowed to manage campus modpacks.
const MANAGER_GROUPS = new Set([
  "super_admin",
  "admin",
  "platform_manager",
  "server_manager",
]);

export const isVustbManager = (account: VustbAccount | null): boolean =>
  !!account &&
  (MANAGER_GROUPS.has(account.userGroup) ||
    Boolean(account.modpackPublishEnabled));

// Groups allowed to delete a whole campus modpack.
const ADMIN_GROUPS = new Set(["super_admin", "admin"]);

export const isVustbAdmin = (account: VustbAccount | null): boolean =>
  !!account && ADMIN_GROUPS.has(account.userGroup);

export interface VustbCheckinResult {
  message: string;
  experienceGained: number;
  account: VustbAccount;
}

export interface VustbFriend {
  friendshipId: number;
  id: number;
  username: string;
  displayName: string;
  avatarUrl: string;
  online: boolean;
  instanceName: string | null;
  lastSeenAt: string | null;
}

export interface VustbFriendMessage {
  id: string;
  sender_id: number;
  recipient_id: number;
  sender: string;
  content: string;
  created_at: string;
}

export interface VustbAnnouncement {
  id: number;
  title: string;
  content: string;
  starts_at: string;
  expires_at?: string | null;
}

export interface VustbServerMessage {
  id: number;
  serverId: number;
  serverName: string;
  serverAddress: string | null;
  sourceType: "server" | "ustbl";
  sender: string;
  content: string;
  metadata?: Record<string, unknown> | null;
  createdAt: string;
}

export interface VustbServerMessageGroup {
  id: number;
  name: string;
  address: string | null;
  status?: Record<string, unknown> | null;
  messages: VustbServerMessage[];
}

export interface VustbTexture {
  hash: string;
  type: "skin" | "cape";
  name: string;
  model: "classic" | "slim";
  isPublic: boolean;
  uploaderName: string;
  createdAt: string | null;
  url: string;
  collected: boolean;
  localBackup?: boolean;
  localBackupId?: string;
}

export interface VustbTexturePage {
  total: number;
  items: VustbTexture[];
}
