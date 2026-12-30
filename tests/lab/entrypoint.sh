#!/bin/sh
# Starts the fake seedbox, then the lab. Runs as an ordinary user throughout.
set -eu
umask 022
key="$HOME/local-key"
if [ ! -f "$key/id_ed25519" ]; then
    mkdir -p "$key"
    ssh-keygen -q -t ed25519 -N '' -C lab-login -f "$key/id_ed25519"
    ssh-keygen -q -t ed25519 -N '' -C lab-host -f "$key/host"
fi
cat >"$key/sshd_config" <<END
Port 2200
ListenAddress 127.0.0.1
HostKey $key/host
AuthorizedKeysFile $key/id_ed25519.pub
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
PidFile none
StrictModes no
AllowTcpForwarding no
X11Forwarding no
MaxStartups 200
MaxSessions 100
PerSourcePenalties no
Subsystem sftp internal-sftp
END
/usr/sbin/sshd -f "$key/sshd_config" -E /tmp/sshd.log
mkdir -p "$HOME/.ssh" && chmod 700 "$HOME/.ssh"
exec /opt/lab/venv/bin/python /opt/lab/server.py
