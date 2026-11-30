# A throwaway SSH server for robotou's remote tests (M7). Never published or used outside tests.
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends openssh-server tmux git \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --shell /bin/bash robotou \
 && mkdir -p /run/sshd
COPY entrypoint.sh /entrypoint.sh
ENTRYPOINT ["/bin/sh", "/entrypoint.sh"]
