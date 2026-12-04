# The conformance campaign's machine: Arch Linux with the fixture runtimes
# install-conformance-fixtures puts in place, booted with systemd so the
# disposable desktop can open its own user scope. Waldo's binaries and the
# checkout come from the host at run time.
FROM archlinux:base
COPY install-conformance-fixtures /tmp/install-conformance-fixtures
RUN /tmp/install-conformance-fixtures --noconfirm \
    && pacman -S --noconfirm --needed git \
    && pacman -Scc --noconfirm \
    && rm /tmp/install-conformance-fixtures
STOPSIGNAL SIGRTMIN+3
