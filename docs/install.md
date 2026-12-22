# Installing SeedSync Revamped

SeedSync Revamped (SeedSync rewritten in Rust) runs in Docker (amd64 and arm64, including Unraid) or as a
Debian/Ubuntu package. Either way, open `http://<server>:8800` afterwards
and fill in the Settings page. Everything travels over SSH (SFTP), so the
seedbox only needs SSH access.

## Unraid

1. Open a terminal on the server (the `>_` icon at the top right) and save
   the template where Unraid looks for your own templates:

   ```sh
   wget -O /boot/config/plugins/dockerMan/templates-user/my-seedsync-revamped.xml \
     https://raw.githubusercontent.com/sledgemasterrrr/seedsync/master/packaging/unraid/seedsync-revamped.xml
   ```

2. In the **Docker** tab choose **Add Container** and pick
   **SeedSync-Revamped** from the **Template** list.
3. Check the two folders:
   - **Appdata** (`/config`): settings and history. To move over from
     SeedSync 0.8.6, point this at the old container's appdata folder.
   - **Downloads** (`/downloads`): where files go.
4. Optional: fill in **Web UI password** to choose the login password.
   Left empty, SeedSync makes one up on first start (see
   [Logging in](#logging-in)).
5. Apply, then open the web UI from the container's menu.

PUID 99 and PGID 100 (Unraid's `nobody:users`) are set for you, so files
end up owned the same way as from other Unraid apps. For key login, put
your private key in a folder and set **SSH keys** to it; it is copied in
with the permissions ssh needs. The `latest` tag follows releases; `edge`
follows every change on master.

## Docker

```sh
docker run -d --name seedsync --restart unless-stopped \
  -p 8800:8800 \
  -e PUID=1000 -e PGID=1000 \
  -v /path/to/config:/config \
  -v /path/to/downloads:/downloads \
  ghcr.io/sledgemasterrrr/seedsync-revamped:latest
```

| Setting | Meaning |
| --- | --- |
| `PUID`, `PGID` | User and group SeedSync runs as and gives new files (default 1000) |
| `UMASK` | Permissions for new files (default 022) |
| `/config` | Settings, history, the seedbox's key fingerprint |
| `/downloads` | Download folder (already filled in on first start) |
| `/keys` (optional) | Folder with your SSH private key, copied in for key login |
| `SEEDSYNC_WEB_PASSWORD` (optional) | Web UI password, set on every start (see [Logging in](#logging-in)) |

SeedSync never runs as root inside the container (unless you set
`PUID=0`). The old way of running 0.8.6, `--user UID:GID` with your
`~/.ssh` mounted at `/home/seedsync/.ssh`, still works.

The image has a health check, so `docker ps` shows whether the web UI is
answering.

## Ubuntu 26.04 LTS / Debian testing

Download the `.deb` for your CPU from the
[latest release](https://github.com/sledgemasterrrr/seedsync/releases/latest)
and install it:

```sh
sudo apt install ./seedsync_*_amd64.deb
```

It asks which user the service should run as (as 0.8.6 did; change it later
with `sudo dpkg-reconfigure seedsync`) and starts the `seedsync` service.
The suggested answer is `seedsync`, a system user made for it with its home
in `/var/lib/seedsync`; avoid `root`. Settings live in that user's
`~/.seedsync`.

A new install only answers on the server itself (`127.0.0.1`). To open the
web UI from other computers, set `SEEDSYNC_BIND=0.0.0.0` in
`/etc/default/seedsync` and run `sudo systemctl restart seedsync`. An
upgrade from 1.0.0 keeps answering on every address and keeps the user you
chose before. It needs lftp 4.9.3 or newer
(older versions have SFTP bugs that can cut files short). Ubuntu 24.04,
Debian 12 and Debian 13 ship lftp 4.9.2, so use Docker there.

```sh
systemctl status seedsync
journalctl -u seedsync -f
```

## Opening it by name or through a reverse proxy

SeedSync answers on its IP address (`http://192.168.1.10:8800`) and on local
names such as `http://tower:8800` or `http://tower.local:8800`. Requests for
any other name get a "doesn't answer to the name" page: that stops a website
you visit from reaching SeedSync through your browser (DNS rebinding). If you
use a reverse proxy or your own domain, open SeedSync by its IP address once,
go to **Settings, Web page and logs, Extra host names**, and add the name,
for example `seedsync.example.com` (`*.example.com` covers every sub-domain).
If the proxy serves SeedSync over HTTPS, have it send
`X-Forwarded-Proto: https` so the login cookie is marked secure. Even with
the login, keep SeedSync inside your network or behind a VPN; don't open
port 8800 to the internet.

## Logging in

The web UI asks for a password. There is one password and no user name.

- **First start:** SeedSync makes up a password and prints it once in its
  log, in a box that starts with `SeedSync web UI password`. On Unraid open
  the container's **Logs**; with Docker run `docker logs seedsync`; with the
  package run `journalctl -u seedsync`. Log in with it, then pick your own
  under **Settings, Login**. Until you do, the page shows a reminder.
- **Set it yourself:** set `SEEDSYNC_WEB_PASSWORD` (the **Web UI password**
  field in the Unraid template). It is applied on every start, so changing
  it in the UI only lasts until the next restart.
- **Forgot it:** run `docker exec -it seedsync seedsync set-password`, type
  the new one twice, then restart the container. For the package:
  `sudo -u seedsync seedsync set-password --config-dir /var/lib/seedsync/.seedsync`
  (use the service's user and its `~/.seedsync`), then
  `sudo systemctl restart seedsync`.

Five wrong passwords from one address within 15 minutes lock that address
out for 15 minutes. A login lasts 30 days of not using it; **Log out** in
Settings ends it, and so does restarting SeedSync.

The Docker image answers on every address (`SEEDSYNC_BIND=0.0.0.0`), since
Docker's port mapping decides who can reach it. Run straight from the
binary or the package, SeedSync answers only on `127.0.0.1` unless you set
`SEEDSYNC_BIND`.

### Upgrading from 1.0.0

1.0.0 had no login; now the web UI asks for a password. The port, folders,
settings, saved server key, queue and download history stay the same, and
half-finished downloads carry on.

**Let running downloads finish first.** 1.0.0 could leave gaps in a download
stopped in its first 10 seconds, and the new version can't see them. Files
1.0.0 already damaged this way are not repaired either: if one was stopped
early, delete the local copy and download it again.

**On Unraid:**

1. On the **Docker** tab, click the container's icon and choose **Stop**.
   Copy its config folder (`/mnt/user/appdata/seedsync-revamped` unless you
   changed it) to a safe place. It holds your seedbox password, so keep the
   copy private.
2. Press **Check for Updates**, then **apply update** next to
   SeedSync-Revamped. Start the container if it isn't running.
3. Click the container's icon and open **Logs**. Look for the box with this
   line and copy the password at its end:

   ```
   SeedSync web UI password (made up on first start): ...
   ```

4. Open the web UI, log in with it, and pick your own password under
   **Settings, Login**.

The password is printed only once, and Unraid drops a container's old log
when the container is updated or edited. If it is gone, use one of the ways
below to set a new one.

**To set the password in the Unraid template instead,** before or after the
update: a container that already exists doesn't get the new **Web UI
password** field by itself, so add it. Click the container's icon, **Edit**,
then **Add another Path, Port, Variable, Label or Device** at the bottom:

- Config Type: **Variable**
- Name: `Web UI password`
- Key: `SEEDSYNC_WEB_PASSWORD`
- Value: your password, at least 8 characters
- Password Mask: **Yes**

Press **Add**, then **Apply**. SeedSync uses this password on every start,
and doesn't make one up. With a shorter one it stops with an error in its
log.

**With Docker or the package,** stop SeedSync and copy its config folder
first too. Then read the password from the log or set
`SEEDSYNC_WEB_PASSWORD` as described under [Logging in](#logging-in).

### Going back to 1.0.0

1.0.0 starts on the config folder 1.1.0 used and keeps the settings, saved
server key, queue and download history. If it ever doesn't, stop it and put
back the copy you made before updating.

1. Let half-done downloads finish first.
2. Stop the container and use the image tag `1.0.0`. On Unraid: **Edit**, set
   **Repository** to `ghcr.io/sledgemasterrrr/seedsync-revamped:1.0.0`, then
   **Apply**.

Keep in mind that 1.0.0:

- has no login, so anyone on your network can open the web page;
- has the old download bugs, so a download that is stopped can end up with
  gaps and still say Downloaded;
- replaces different files that are already there when it extracts, whatever
  **Replace existing files when extracting** was set to.

## Moving over from SeedSync 0.8.6

Use the same config folder: the old container's `/config`, or `~/.seedsync`
for the old package. On first start SeedSync reads `settings.cfg`,
`controller.persist` and `autoqueue.persist` into its new database. Your
settings, the list of files already downloaded and extracted, and your
auto-queue patterns come along, so nothing is downloaded a second time. The
old files are only read, never changed, so going back to 0.8.6 still works.

## Comparing the two download engines

Settings has a **Download engine** choice: lftp (the default) or SeedSync's
own SFTP downloader. To see which is faster with your seedbox:

```sh
docker exec -u seedsync seedsync seedsync benchmark "Some.Big.File.mkv" --runs 3 --dir /downloads/.bench
```

(`-u seedsync` runs it as your PUID, so the test folder belongs to you.)

It downloads that item with both, checks the copies are identical, deletes
them, and prints the speeds. Your download folder and history are not
touched. `--dir` needs room for one copy.

To find the best settings for several downloads at once, give several names.
Four files of about 250 MB each make a good short test of about 16 GB:

```sh
docker exec -it -u seedsync seedsync seedsync benchmark "One.mkv" "Two.mkv" "Three.mkv" "Four.mkv" --limit 64 --dir /downloads/.bench
```

It tries one and four at a time with 4 and 16 connections per file. Choose
the values yourself with lists, such as `--parallel 1,2,4 --connections 4,8,16`.

- `--parallel` is **Downloads at the same time** and `--connections` is
  **Connections per single file** (and per file inside a folder).
- `--limit` is **Connection limit**, shared by the downloads running at once.
  Raise it in steps: many seedboxes refuse, or ban for a while, too many
  connections.
- The size of the whole test is printed before anything is downloaded. More
  than 50 GB is refused unless you raise `--max-gb`.
- The test only writes to a new folder of its own inside `--dir`, and deletes
  only that.
- Don't move or rename the test's folder while it runs. The test checks for that
  4 times a second and stops, but a running download could still write to the
  old path in between.
- Pause other downloads while it runs. Ctrl+C stops it and deletes its files.
