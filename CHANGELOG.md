# Changelog

All notable changes to SeedSync Revamped. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

Every download is now checked against the seedbox before it counts, and
SeedSync never overwrites or deletes a file it didn't download.

### Added

- **New "Not checked" state.** A copy that was already in the download
  folder, or that the seedbox had no tool to check, is shown as Not
  checked. You can use it, and it is never downloaded again on its own.
  It isn't extracted automatically, and deleting it on the seedbox asks
  for confirmation. The new **Check** button compares it with the seedbox
  without changing anything.

### Fixed

- **Every finished download is checked against the seedbox.** Before a file
  counts as Downloaded, its SHA-256 is compared with the seedbox copy's.
  The seedbox can use `sha256sum`, `shasum`, `openssl`, `python3` or
  `perl`. The size and date are read before and after, so a file that
  changed on the seedbox in the meantime is fetched again rather than
  called different. A copy that doesn't match, or that the seedbox changed
  while it was fetched, is fetched again; after three tries SeedSync stops,
  shows a problem, and leaves the files alone. The count is kept across
  restarts. While a download is checked the list says **Checking** (Stop
  ends it), then **Finishing** while it is moved into place.
- **A check covers both copies as they were.** If a file changes here or
  on the seedbox afterwards (a new date, even at the same size, or one
  file inside a folder), the copy is Not checked again. Files extracted
  next to it don't count. A new download forgets the old check.
- **SeedSync never overwrites a file it didn't download.** Every download
  is written into a hidden `.seedsync-fetch` folder inside the download
  folder, and nothing in the download folder itself is written to while
  it downloads. Apps watching the folder only ever see finished files.
  The new copy goes into place only once it has been checked, and only
  the files that were checked are moved. A copy that couldn't be checked
  goes into place only if nothing is in its way, also nothing that
  arrived a moment ago; otherwise what is there is kept (and the new copy
  doesn't count as downloaded). Before the first move, a list of every move is saved to disk. If moving stops part
  way (an error, a crash, a power cut), nothing is put back or
  overwritten: every file is kept, the message says where, and the next
  try finishes from the list. Old files are let go only once every new
  one is in place, saved to disk, read again and matching the checked
  copy (all of them: if one changed, every old file stays), and only if
  nobody changed them meanwhile. A partial download an older version
  left (lftp's file or its `.lftp` temporary file, or a whole folder) is
  never written to: it is copied once into the fetch folder, holes and
  dates kept, and continued there. Stop ends that copy at once, a copy
  cut off by a crash is removed at the next start, and if the original
  changes during the copy or after it, that version is kept rather than
  replaced: SeedSync notes what was there before it copies the first byte
  and replaces only exactly that. If it changes while it is copied, the
  copy is tried again later. A `.lftp` file is only replaced as an old
  partial when temporary names are on and lftp's record of it is next to
  it; any other file with that ending is left alone.
- **A stopped download can be deleted with temporary names on.** Delete
  local also removes the `.lftp` file and its records.
- **Folders holding the only copy of a file are kept.** Deleting an item
  or extracting over a folder stops with a message if old files a
  download replaced are still kept inside it.
- **Finished downloads are saved to disk before they count.** Downloaded
  files are flushed to disk before the check. The built-in SFTP
  downloader also flushes its data before each progress save, so a power
  cut can't leave a progress file that is ahead of the data.
- **lftp no longer creates links in the download folder.** A link inside a
  seedbox folder could become a local link pointing outside it. Such links
  are now left out by both engines. A folder that keeps missing files
  stops after three tries with a problem that says why.
- **A restart during the check no longer leaves a download half-done.** The
  download is resumed and checked again.
- **Downloaded means the exact size.** A local copy bigger than the seedbox
  copy is no longer shown as Downloaded.
- **Deleting on the seedbox needs a checked copy here.** Without one, the
  UI asks you to confirm with "Delete it anyway". With one, the seedbox
  folder is listed again, every file of that listing is compared with the
  copy here, and it is listed once more. Only those checked files are
  deleted (and folders left empty): nothing is deleted if anything
  doesn't match or changed meanwhile, and a file that arrives just then
  stays.
- **The database is saved before it is upgraded.** This version adds to
  the database, and 1.0.0 and 1.1.0 won't open the newer one. So before
  upgrading, SeedSync saves the old one as `seedsync.db.v2-backup` next to
  it (private, like the database). To go back, stop SeedSync and
  put that file back as `seedsync.db` (delete `seedsync.db-wal` and
  `seedsync.db-shm`). If the copy can't be saved, nothing is upgraded and
  SeedSync says why.
- **The built-in SFTP downloader is no longer held back by the disk.** It
  left flushing the file to disk until the last byte had arrived, so a large
  file could spend as long on that as on the download. It now flushes while
  it downloads.
- **The built-in SFTP downloader stays within the connection limit.** Its
  checks before and after each file could open extra connections.
- **A disk error during a download is never missed.** The built-in
  downloader ends the download with a clear error, and the queue tries again
  later from the last part known to be safe. Stopping a download also waits
  for disk work still running, which is kept short: at most 256 MB per
  download is waiting for a slow disk at any time.
- **Seedbox permission errors are retried** instead of being dropped.
- **SSH key login works with lftp** using the same key files as the scan,
  including when the container runs as root (`PUID=0`).
- **The saved queue belongs to one seedbox account and folder.** Changing
  either clears the old queue with a notice.
- **An unreadable old SeedSync config stops the import** before anything is
  written, so it is tried again on the next start.

## [1.1.0] - 2026-12-22

A login for the web page, and fixes for downloads that could end up damaged.
Everyone on 1.0.0 should update.

### Before you update

- **Let running downloads finish first.** 1.0.0 could leave gaps in a
  download that was stopped in its first 10 seconds, and 1.1.0
  can't see those gaps.
- **Then stop SeedSync and copy its config folder,** so you can always go
  back. "Going back to 1.0.0" in
  [docs/install.md](https://github.com/sledgemasterrrr/seedsync/blob/master/docs/install.md#going-back-to-100)
  says how.
- **Files 1.0.0 already damaged are not repaired.** If a file or folder was
  downloaded with lftp and was stopped early (a restart, a pause, a crash),
  or was resumed after you set its connections to 1, delete the local copy
  and download it again. It can be damaged even though it has the right size
  and says Downloaded.
- **The web page now asks for a password.** SeedSync makes one up on the
  first start and prints it in its log. The steps for Unraid, Docker and the
  package are under "Upgrading from 1.0.0" in
  [docs/install.md](https://github.com/sledgemasterrrr/seedsync/blob/master/docs/install.md#upgrading-from-100).

Your settings, saved server key, queue and download history stay as they
are, and half-finished downloads carry on.

### Security

- **The web page has a login.** One password, no user name. Set your own
  under Settings, Login, with `SEEDSYNC_WEB_PASSWORD`, or with
  `seedsync set-password`. Five wrong guesses from one address lock it out
  for 15 minutes.
- **The seedbox's key is checked everywhere.** After the first scan saves the
  key, the scanner's reconnects, lftp and Settings' Test connection all use
  that key instead of trusting whatever key answers.
- **The seedbox password is never saved in a database others can read.** If
  the database file can't be made private (some network shares ignore
  permissions), saving the password fails with an explanation instead.
- **Safer defaults outside Docker.** SeedSync answers only on `127.0.0.1`
  unless `SEEDSYNC_BIND` says otherwise, and new installs of the `.deb` run
  as a `seedsync` system user instead of suggesting root. Upgrades of the
  `.deb` keep `0.0.0.0` and the user chosen before. The Docker image still
  answers on every address.
- **Extracted archives can't leave links to other places.** Links in an
  archive that point outside the extract folder are left out, for every
  format; the rest is extracted and the log names what was left out.

### Fixed: downloads

- **Stopped downloads no longer end up with gaps.** With lftp, a download
  stopped within its first 10 seconds could skip parts when it resumed,
  leave zeros there and still show as Downloaded.
- **Going down to one connection no longer damages a half-done download.**
  With lftp, a download stopped part-way and resumed with "Connections per
  single file" or "Connections per file inside a folder" set to 1 kept gaps
  in its files.
- **Resumed downloads can't mix two files.** The built-in SFTP downloader
  records which seedbox file (size and modification time) a partial
  download came from and starts over if it changed. Before finishing, it
  checks the file didn't change on the seedbox while downloading.
- **The connection limit now works with lftp.** lftp 4.9 ignores its own
  limit setting, so one folder could open 64 connections with the limit at
  32. SeedSync now starts fewer files or connections per file so the limit
  holds, also when it is lower than the number of downloads at once. A
  download that was half done when you lowered the limit can still go over
  it until it finishes.
- **An incomplete seedbox listing no longer drops queued downloads.** If the
  listing stops early or skips unreadable folders, files missing from it
  are kept instead of being treated as deleted.
- **Changing the seedbox or folders mid-download can't mix up history.**
  Downloads, scans and extractions started under the old settings are
  stopped and their late results ignored.
- **Switching "Download to a temporary name first" during a download** no
  longer loses its progress display, and a retry goes on with the partial
  file instead of starting over and leaving it behind.
- **Stop works right after a download starts.** For a moment it was refused
  because the page still had the old state.

### Fixed: extraction

- **Extraction never leaves half-written or silently replaced files.**
  Archives unpack into a hidden work folder and are moved in only when
  complete; if that last step fails or is stopped, everything goes back to
  how it was. Existing files with different contents stop the extraction with
  a clear message, unless the new **Replace existing files when extracting**
  setting is on.
- **Extracting to a folder that ignores upper and lower case loses
  nothing.** On such folders (many SMB shares), `README` and `readme` are the
  same file. Archives holding both used to lose one without a word; now
  nothing is extracted and the message says why. Folders that keep them
  apart work as before.
- **Files set aside during an extraction are kept.** After a crash, or an
  undo that couldn't finish, a hidden folder named
  `.seedsync-extract-backup-...` can stay in the extract folder. It holds
  the files that were set aside, and `original-names.txt` in it says where
  each one belongs. While it has files in it, SeedSync won't delete or
  replace the folder it is in.
- **Good to know:** on SMB, NFS and Unraid user shares, undoing a failed
  extraction can remove a change someone made to a just-extracted file, if
  its size and modification time stayed the same.

### Fixed: settings and web page

- **Number settings save again.** Changing any number on the Settings page
  (the SSH port, connection counts, scan times, the web page port) failed
  with "error 422", and so did Test connection with a new port.
- **Bad values say what to enter.** Each number shows its allowed range, a
  pasted `sftp://` address and a `~/` folder are tidied, and a user name,
  port or folder typed into the address box is explained. The page jumps to
  the first box that needs fixing.
- **Settings can't lock you out.** A web page port that is taken, and an
  extra host names list without the name you are using, are refused instead
  of saved. Host names pasted as links work.
- **Unsaved settings survive a look at another page**, the Save button is no
  longer covered by messages on phones, and pressing Enter without a change
  no longer says "Settings saved".
- **Test connection** only checks the seedbox boxes, names what is missing
  the way the page does, and gives slow seedboxes up to a minute instead of
  15 seconds. It says so when only the folder listing was too slow.
- **Detailed logs** switch on and off without a restart.
- **Saving settings retries waiting downloads right away**, and a new
  download folder clears warnings about the old one.
- **Logs keep updating after SeedSync restarts**, after 1500 lines and
  when the window changes size, and Copy works when SeedSync is opened over
  plain http.
- **Any auto-queue pattern can be removed**, also `.` and `..`.
- The Files page no longer calls the folders empty when the seedbox can't be
  reached, and the Login settings say so when `SEEDSYNC_WEB_PASSWORD` sets
  the password.

### Added

- **`seedsync benchmark` tests several downloads at once.** Give it several
  names and lists for `--parallel`, `--connections` and `--limit`, and it
  times every combination with both engines, counting until the files are
  really on disk. Copies are checked against checksums made on the seedbox.
  It shows the size of the test first and refuses more than 50 GB unless
  `--max-gb` allows it. How to run it is in
  [docs/install.md](https://github.com/sledgemasterrrr/seedsync/blob/master/docs/install.md).

## [1.0.0] - 2026-12-21

The first release of SeedSync Revamped: SeedSync v0.8.6 rewritten in Rust,
with the same job (sync a seedbox folder to a local folder over SSH) and the
same settings, plus a new web UI, faster downloads and automatic recovery.

### Added

- **New web UI** with light and dark mode, live status over a single event
  stream, and a phone-friendly layout.
- **Problems explain themselves.** Every problem shows plain words, numbered
  steps and fix buttons: Retry now, Reconnect, Restart download, Clear job,
  Accept the new host key, Re-check disk space and Open settings. The status
  bar always says what SeedSync is doing, so it never sits frozen.
- **Automatic recovery.** Failed scans and downloads retry with backoff, a
  download that makes no progress for 2 minutes is restarted, a full disk
  pauses downloads until there is room, and downloads resume from what is
  already on disk.
- **Re-download protection.** Files you already downloaded and then moved or
  deleted locally are not downloaded again by auto-queue. Each skip is
  logged, a "Previously downloaded" list has a Download again button, and the
  protection can be turned off per top-level folder.
- **Two download engines.** lftp (the default, as in v0.8.6, now driven
  without screen-scraping) and a built-in segmented SFTP downloader. Both
  read and write lftp's resume files, so either can continue the other's
  partial download. `seedsync benchmark <NAME>` times both on your seedbox.
- **Archive extraction and delete** on both sides, with plain-English errors.
- **Packages:** a multi-arch Docker image (amd64 and arm64) at
  `ghcr.io/sledgemasterrrr/seedsync-revamped`, an Unraid template, and a
  `.deb` for Ubuntu 26.04 and Debian testing with a systemd service.
- **Upgrade from v0.8.6:** `settings.cfg`, the download history and the
  auto-queue patterns are imported on first start (or with
  `seedsync import-legacy`). The old files are only read, never changed.
  The web UI keeps port 8800.
- `seedsync healthcheck`, used by the Docker image's health check.

### Security

- Everything goes over SSH (SFTP). There is no FTP mode. The client never
  offers the unencrypted `none` cipher or MAC.
- The seedbox's host key is pinned on the first scan. lftp's ssh is handed
  that exact key and refuses any other, and a changed key stops all
  transfers until you accept it in the UI after a warning.
- The password never appears on a command line, in a URL, in the web API's
  answers or in the logs. The database that stores it is readable only by
  its owner.
- The web UI refuses cross-site writes and requests for host names it was
  not opened by (DNS rebinding). IP addresses and local names such as
  `tower` or `tower.local` always work; other names, such as a reverse
  proxy's, go in Settings under Extra host names.

### Testing

- Integration tests against a real OpenSSH server with fault injection
  (dropped connections, latency, killed lftp, full disk, restarts).
- Property tests and coverage-guided fuzzing for every parser that reads
  outside data, run on every pull request and nightly.
- A soak test that runs the release build for hours through outages and
  crash drills and fails on any leak, stall, wrong byte or re-download.

[Unreleased]: https://github.com/sledgemasterrrr/seedsync/compare/v1.1.0...HEAD
[1.1.0]: https://github.com/sledgemasterrrr/seedsync/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/sledgemasterrrr/seedsync/releases/tag/v1.0.0
