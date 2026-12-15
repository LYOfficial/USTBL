export enum TaskTypeEnums {
  Download = "download",
  Upload = "upload",
}

export type TaskType = `${TaskTypeEnums}`;

export type DownloadRetryPolicy =
  | { strategy: "standard" }
  | { strategy: "resumable"; maxAttempts: number };

export interface DownloadTransferOptions {
  fallbackSources?: string[];
  retryPolicy?: DownloadRetryPolicy;
}

export interface DownloadTaskParam {
  taskType: TaskTypeEnums.Download;
  src: string;
  dest: string; // destination path
  filename?: string; // destination filename
  sha1?: string;
  customHeaders?: Record<string, string>; // custom headers for the download request
  transferOptions?: DownloadTransferOptions;
}

export type TaskParam = DownloadTaskParam;

export interface DownloadTaskPayload {
  taskType: TaskTypeEnums.Download;
  src: string;
  dest: string; // destination path
  filename: string; // destination filename
  sha1: string;
  customHeaders?: Record<string, string>; // custom headers for the download request
  transferOptions?: DownloadTransferOptions;
}

/** An upload the launcher runs itself; it only ever appears on the list. */
export interface UploadTaskPayload {
  taskType: TaskTypeEnums.Upload;
  filename: string;
}

export type TaskPayload = DownloadTaskPayload | UploadTaskPayload;

export enum TaskDescStatusEnums {
  Stopped = "Stopped",
  Cancelled = "Cancelled",
  Completed = "Completed",
  InProgress = "InProgress",
  Failed = "Failed",
  Waiting = "Waiting",
}

export interface TaskDesc {
  taskId: number;
  taskGroup: string | null;
  payload: TaskPayload;
  current: number;
  total: number;
  status?: TaskDescStatusEnums;
  progress?: number;
  reason?: string;
  estimatedTime?: Duration; // estimated time remaining in seconds
  speed?: number; // speed in bytes per second
}

export interface TaskGroupDesc {
  taskDescs: TaskDesc[];
  taskGroup: string;
  status: GTaskEventStatusEnums;
  finishedCount?: number;
  progress?: number;
  reason?: string;
  estimatedTime?: Duration; // estimated time remaining in seconds
}

export enum PTaskEventStatusEnums {
  Created = "Created",
  Started = "Started",
  InProgress = "InProgress",
  Completed = "Completed",
  Failed = "Failed",
  Stopped = "Stopped",
  Cancelled = "Cancelled",
}

export interface Duration {
  secs: number; // seconds
  nanos: number; // nanoseconds
}

export interface InProgressPTaskEventStatus {
  status: PTaskEventStatusEnums.InProgress;
  total?: number;
  percent: number;
  current: number;
  estimatedTime: Duration; // estimated time remaining
  speed: number; // speed in bytes per second
}

export interface StartedPTaskEventStatus {
  status: PTaskEventStatusEnums.Started;
  total: number; // total size in bytes
}

export interface CreatedPTaskEventStatus {
  status: PTaskEventStatusEnums.Created;
  desc: TaskDesc; // task description
}

export interface CompletedPTaskEventStatus {
  status: PTaskEventStatusEnums.Completed;
}

export interface FailedPTaskEventStatus {
  status: PTaskEventStatusEnums.Failed;
  reason: string; // error message
}

export interface StoppedPTaskEventStatus {
  status: PTaskEventStatusEnums.Stopped;
}

export interface CancelledPTaskEventStatus {
  status: PTaskEventStatusEnums.Cancelled;
}

export interface PTaskEventPayload {
  id: number;
  taskGroup: string;
  event:
    | InProgressPTaskEventStatus
    | StartedPTaskEventStatus
    | CreatedPTaskEventStatus
    | CompletedPTaskEventStatus
    | FailedPTaskEventStatus
    | StoppedPTaskEventStatus
    | CancelledPTaskEventStatus;
}

export enum GTaskEventStatusEnums {
  Started = "Started",
  Failed = "Failed",
  Completed = "Completed",
  Stopped = "Stopped",
  Cancelled = "Cancelled",
}

export interface GTaskEventPayload {
  taskGroup: string;
  event: GTaskEventStatusEnums;
}
