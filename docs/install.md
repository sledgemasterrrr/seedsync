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
4. Apply, then open the web UI from the container's menu.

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
Settings live in that user's `~/.seedsync`. It needs lftp 4.9.3 or newer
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
SeedSync has no login of its own, as in 0.8.6, so only expose it outside
your network behind a proxy that asks for one.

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
touched. `--dir` needs room for two copies.
