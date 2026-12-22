// How each setting is shown on the Settings page: friendly label, help text
// and input type, grouped by what the user is trying to do. Keys match
// crates/core/src/settings.rs.

export type Kind = "text" | "number" | "bool" | "secret" | "select";

export interface Field {
  section: string;
  key: string;
  label: string;
  help?: string;
  kind: Kind;
  placeholder?: string;
  /** The choices for a "select" field. */
  options?: { value: string; label: string }[];
  /** Only shown when this other bool field is on (true) or off (false). */
  when?: { key: string; is: boolean };
}

export interface Group {
  title: string;
  intro?: string;
  fields: Field[];
}

const L = "Lftp";
const C = "Controller";

export const GROUPS: Group[] = [
  {
    title: "Seedbox connection",
    intro: "Everything goes over SSH (SFTP), so your files and password are always encrypted in transit.",
    fields: [
      { section: L, key: "remote_address", label: "Seedbox address", kind: "text", placeholder: "seedbox.example.com" },
      { section: L, key: "remote_port", label: "SSH port", kind: "number" },
      { section: L, key: "remote_username", label: "User name", kind: "text" },
      {
        section: L,
        key: "use_ssh_key",
        label: "Log in with an SSH key",
        help: "Uses the key in the .ssh folder of the user SeedSync runs as (id_ed25519, id_ecdsa or id_rsa).",
        kind: "bool",
      },
      {
        section: L,
        key: "remote_password",
        label: "Password",
        kind: "secret",
        when: { key: "use_ssh_key", is: false },
      },
      {
        section: L,
        key: "remote_path",
        label: "Seedbox folder",
        help: "The folder on the seedbox to download from. Without a / at the start it is looked up in your seedbox home folder.",
        kind: "text",
        placeholder: "/home/me/downloads/complete",
      },
    ],
  },
  {
    title: "Downloads",
    intro: "Speed settings and the engine apply to downloads that start after you save.",
    fields: [
      {
        section: L,
        key: "local_path",
        label: "Download folder",
        help: "Where files are saved. In Docker this is usually /downloads.",
        kind: "text",
        placeholder: "/downloads",
      },
      { section: L, key: "num_max_parallel_downloads", label: "Downloads at the same time", kind: "number" },
      {
        section: L,
        key: "num_max_parallel_files_per_download",
        label: "Files at the same time per folder",
        kind: "number",
      },
      {
        section: L,
        key: "num_max_connections_per_root_file",
        label: "Connections per single file",
        help: "More connections can make one big file download faster.",
        kind: "number",
      },
      {
        section: L,
        key: "num_max_connections_per_dir_file",
        label: "Connections per file inside a folder",
        kind: "number",
      },
      {
        section: L,
        key: "num_max_total_connections",
        label: "Connection limit",
        help: "Cap on all connections together, shared evenly between the downloads that may run at the same time: a limit of 16 with 2 downloads gives each 8. 0 means no cap.",
        kind: "number",
      },
      {
        section: L,
        key: "use_temp_file",
        label: "Download to a temporary name first",
        help: "Files get their real name only when complete, so other apps never pick up half a file.",
        kind: "bool",
      },
      {
        section: L,
        key: "transfer_engine",
        label: "Download engine",
        help: "lftp is the tried and tested default. SeedSync's own downloader also uses SFTP and is often faster on far-away seedboxes. Either one can finish a download the other started.",
        kind: "select",
        options: [
          { value: "lftp", label: "lftp (default)" },
          { value: "native", label: "SeedSync downloader" },
        ],
      },
    ],
  },
  {
    title: "Auto-queue",
    fields: [
      { section: "AutoQueue", key: "enabled", label: "Download new files automatically", kind: "bool" },
      {
        section: "AutoQueue",
        key: "patterns_only",
        label: "Only files that match a pattern",
        help: "Patterns are set on the Auto-queue page.",
        kind: "bool",
      },
      { section: "AutoQueue", key: "auto_extract", label: "Extract archives after download", kind: "bool" },
    ],
  },
  {
    title: "Extraction",
    fields: [
      {
        section: C,
        key: "use_local_path_as_extract_path",
        label: "Extract next to the download",
        kind: "bool",
      },
      {
        section: C,
        key: "extract_path",
        label: "Extract to",
        kind: "text",
        when: { key: "use_local_path_as_extract_path", is: false },
      },
      {
        section: C,
        key: "extract_overwrite",
        label: "Replace existing files when extracting",
        help: "Off: if an archive holds a file that is already in the extract folder with different contents, the extraction stops and changes nothing.",
        kind: "bool",
      },
    ],
  },
  {
    title: "Scanning",
    intro: "How often SeedSync looks for changes. Times are in milliseconds (1000 = 1 second).",
    fields: [
      { section: C, key: "interval_ms_remote_scan", label: "Seedbox scan every", kind: "number" },
      { section: C, key: "interval_ms_local_scan", label: "Download folder scan every", kind: "number" },
      {
        section: C,
        key: "interval_ms_downloading_scan",
        label: "Progress update every",
        kind: "number",
      },
    ],
  },
  {
    title: "Web page and logs",
    fields: [
      {
        section: "Web",
        key: "port",
        label: "Web page port",
        help: "Takes effect after SeedSync restarts. In Docker, change the port mapping instead.",
        kind: "number",
      },
      {
        section: "Web",
        key: "allowed_hosts",
        label: "Extra host names",
        help: "SeedSync always answers on its IP address and on local names like tower or tower.local. Add any other name you open it by, such as a reverse proxy's seedsync.example.com (separate several with commas). This stops other websites from reaching SeedSync through your browser.",
        kind: "text",
        placeholder: "seedsync.example.com",
      },
      {
        section: "General",
        key: "debug",
        label: "Detailed logs",
        help: "Adds debug lines to the log. Pick Everything on the Logs page to see them.",
        kind: "bool",
      },
    ],
  },
];
