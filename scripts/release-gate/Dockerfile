# A plain Linux desktop a stranger might have: Node, gedit and a window manager, and nothing of computah's.
FROM node:22-trixie-slim
RUN apt-get update -qq && apt-get install -y --no-install-recommends at-spi2-core ca-certificates dbus dbus-x11 file \
    gedit openbox procps x11-utils xauth xvfb && rm -rf /var/lib/apt/lists/*
USER node
WORKDIR /home/node
