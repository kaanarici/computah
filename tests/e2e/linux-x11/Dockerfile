# Disposable X11 desktop for text.py and drag.py. Holds no driver code: the binary and tests are mounted read-only.
FROM debian:trixie-slim
RUN apt-get update -qq && apt-get install -y --no-install-recommends \
    at-spi2-core chromium dbus dbus-x11 fonts-noto-core gir1.2-gtk-3.0 gir1.2-webkit2-4.1 libasound2t64 libnss3 libxres1 \
    nodejs npm openbox python3-gi x11-utils xauth xdotool xfwm4 xserver-xorg-core xserver-xorg-video-dummy xvfb && rm -rf /var/lib/apt/lists/*
COPY package.json package-lock.json /opt/electron/
RUN cd /opt/electron && npm ci --no-audit --no-fund && node -e "require('electron')" && rm -rf /root/.npm /root/.cache
RUN useradd -m tester
USER tester
