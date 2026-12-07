# A throwaway SSH server for robotou's remote tests (M7). Never published or used outside tests.
# trixie: its glibc runs robotou as the CI runner builds it (the server test uploads it).
FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends openssh-server git libpam-google-authenticator \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --shell /bin/bash robotou \
 && useradd --create-home --shell /bin/bash robotou-pw \
 && useradd --create-home --shell /bin/bash robotou-code \
 && mkdir -p /run/sshd
COPY entrypoint.sh /entrypoint.sh
ENTRYPOINT ["/bin/sh", "/entrypoint.sh"]
