# syntax=docker/dockerfile:1
#
# The SeedSync test lab, see README.md. Build from this folder:
#   docker build -t seedsync-lab tests/lab
#
# Same base as the SeedSync image, so lftp, ssh and 7-Zip are the same ones.
FROM ubuntu:26.04

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
        ca-certificates lftp openssh-client openssh-server 7zip 7zip-rar \
        python3 python3-venv tini util-linux-extra \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 99 --gid 100 --create-home --shell /bin/bash lab \
 && mkdir /lab && chown lab:users /lab

COPY requirements.txt /opt/lab/
RUN python3 -m venv /opt/lab/venv \
 && /opt/lab/venv/bin/pip install --no-cache-dir --disable-pip-version-check -r /opt/lab/requirements.txt
COPY *.py *.sh /opt/lab/

# Unraid's nobody:users. Nothing in here needs root.
USER 99:100
ENV HOME=/home/lab LANG=C.UTF-8 LC_ALL=C.UTF-8 PYTHONDONTWRITEBYTECODE=1
VOLUME ["/lab"]
EXPOSE 8765
HEALTHCHECK --interval=30s --timeout=10s --start-period=20s \
    CMD ["/opt/lab/venv/bin/python", "-c", "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8765/healthz', timeout=5)"]
ENTRYPOINT ["/usr/bin/tini", "--", "/opt/lab/entrypoint.sh"]
