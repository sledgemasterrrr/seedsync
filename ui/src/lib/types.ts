// Shapes of the JSON the SeedSync server sends. Kept in step with the Rust
// types in crates/core (ModelFile) and crates/supervisor (Snapshot, Problem).

export type FileState =
  | "default"
  | "downloading"
  | "queued"
  | "downloaded"
  | "deleted"
  | "extracting"
  | "extracted"
  | "unchecked";

export interface ModelFile {
  name: string;
  is_dir: boolean;
  state: FileState;
  remote_size: number | null;
  local_size: number | null;
  transferred_size: number | null;
  downloading_speed: number | null;
  eta_secs: number | null;
  is_extractable: boolean;
  local_created: number | null;
  local_modified: number | null;
  remote_created: number | null;
  remote_modified: number | null;
  // What a download does after its last byte; absent otherwise.
  phase?: "checking" | "finishing";
  children: ModelFile[];
}

export type RemoteState =
  | { state: "connecting" }
  | { state: "connected" }
  | { state: "retrying"; error: string; next_try_at: number }
  | { state: "failed"; error: string };

export type FixAction =
  | { action: "retry_now" }
  | { action: "reconnect" }
  | { action: "restart_download"; name: string }
  | { action: "clear_job"; name: string }
  | { action: "accept_new_host_key" }
  | { action: "recheck_disk_space" }
  | { action: "open_settings" };

export interface Problem {
  id: { kind: string; name?: string };
  title: string;
  detail: string;
  steps: string[];
  actions: FixAction[];
  blocks_downloads: boolean;
}

export interface QueueView {
  name: string;
  running: boolean;
  attempts: number;
  last_error: string | null;
  retry_in_secs: number | null;
}

export interface PreviouslyDownloaded {
  name: string;
  remote_size: number | null;
  local_size: number | null;
  protected: boolean;
}

export interface Notice {
  at: number;
  text: string;
}

export interface ExtractView {
  name: string;
  running: boolean;
  percent: number | null;
  error: string | null;
}

export interface Snapshot {
  files: ModelFile[];
  remote: RemoteState;
  last_remote_scan_at: number | null;
  activity: {
    scanning: boolean;
    downloading: number;
    waiting: number;
    paused_because: string | null;
  };
  problems: Problem[];
  queue: QueueView[];
  previously_downloaded: PreviouslyDownloaded[];
  patterns: string[];
  notices: Notice[];
  extractions: ExtractView[];
  deleting: string[];
}

export interface LogLine {
  id: number;
  at_ms: number;
  level: string;
  target: string;
  message: string;
}

export interface SettingView {
  key: string;
  value: string;
  secret: boolean;
  has_value: boolean;
}

export interface SettingsResponse {
  sections: Record<string, SettingView[]>;
  missing: string[];
}

export interface About {
  app: string;
  version: string;
  lftp_version: string | null;
  ui_built: boolean;
  config_dir: string | null;
}

export type FileCommand =
  | "queue"
  | "stop"
  | "extract"
  | "delete-local"
  | "delete-remote"
  | "delete-remote-anyway"
  | "check"
  | "download-again";
