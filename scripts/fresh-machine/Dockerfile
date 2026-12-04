# The fresh machine: a disposable Arch Linux guest with a Niri session, Claude
# Code and the toolchain the README names, and nothing else of anyone's.
# `fresh-machine build` builds the `image` stage into a directory and the
# `tools` stage as the local image that boots and reads the guest's disks.

# qemu and the ext4 tools, so the host needs only Docker and /dev/kvm.
FROM archlinux:base AS tools
RUN pacman -Syu --noconfirm --needed qemu-base e2fsprogs \
    && pacman -Scc --noconfirm

# The guest's root filesystem.
FROM archlinux:base AS guest
ARG CLAUDE_CODE_CHANNEL=stable
# A newcomer's machine has its packages' documentation, and the Niri default
# configuration is among it.
RUN sed -i '/^NoExtract/d' /etc/pacman.conf \
    && pacman -Syu --noconfirm --needed \
        base linux mkinitcpio sudo nano less curl \
        niri xdg-desktop-portal-gtk xwayland-satellite xorg-xwayland mesa \
        alacritty fuzzel grim ttf-dejavu gnome-text-editor gnome-calculator \
        rust base-devel libxkbcommon git jq rsync \
        xorg-server-xvfb dbus at-spi2-core \
    && pacman -Scc --noconfirm

# The kernel's own install hook ran against the build host's hardware; the
# guest boots from virtio disks, so build its initramfs without autodetection.
RUN kernel="$(ls /usr/lib/modules)" \
    && sed -i 's/^MODULES=.*/MODULES=(virtio_blk virtio_pci virtio_net ext4)/' /etc/mkinitcpio.conf \
    && mkinitcpio -S autodetect -k "$kernel" -g /boot/initramfs-linux.img \
    && cp "/usr/lib/modules/$kernel/vmlinuz" /boot/vmlinuz-linux

RUN echo 'en_US.UTF-8 UTF-8' >/etc/locale.gen && locale-gen \
    && echo 'LANG=en_US.UTF-8' >/etc/locale.conf \
    && echo 'KEYMAP=us' >/etc/vconsole.conf \
    && ln -sf /usr/share/zoneinfo/UTC /etc/localtime \
    && useradd --create-home --uid 1000 --groups wheel --shell /bin/bash user \
    && passwd --lock root

COPY guest/ /tmp/guest/
RUN cd /tmp/guest \
    && install -Dm0440 sudoers /etc/sudoers.d/wheel \
    && install -Dm0644 autologin.conf /etc/systemd/system/getty@tty1.service.d/autologin.conf \
    && install -Dm0644 wired.network /etc/systemd/network/20-wired.network \
    && install -Dm0644 walkthrough-seed.service /etc/systemd/system/walkthrough-seed.service \
    && install -Dm0755 take-seed /usr/local/lib/walkthrough/take-seed \
    && install -Dm0644 walkthrough.service /etc/systemd/user/walkthrough.service \
    && install -Dm0644 virtual-display.service /etc/systemd/user/virtual-display.service \
    && install -Dm0644 niri-on-virtual-display.conf \
        /etc/systemd/user/niri.service.d/virtual-display.conf \
    && install -Dm0755 join-session /usr/local/lib/walkthrough/join-session \
    && install -d /etc/niri \
    && { cat /usr/share/doc/niri/default-config.kdl; \
         printf '\nspawn-at-startup "/usr/local/lib/walkthrough/join-session"\n'; } \
        >/etc/niri/config.kdl \
    && install -Dm0755 run-walkthrough /usr/local/lib/walkthrough/run-walkthrough \
    && install -Dm0644 -o user -g user bash_profile /home/user/.bash_profile \
    && install -d -o user -g user -m 0755 /var/lib/walkthrough \
    && systemctl enable getty@tty1.service systemd-networkd.service systemd-resolved.service \
        walkthrough-seed.service \
    && rm -rf /tmp/guest

# Claude Code from its own installer, into the user's home as a newcomer
# would have it, with no login: the login is handed to each run.
USER user
RUN curl -fsSL https://claude.ai/install.sh | bash -s "$CLAUDE_CODE_CHANNEL" \
    && ~/.local/bin/claude --version
USER root

# The guest's disk, kernel and initramfs. The guest's tree is bind-mounted
# writable so the files Docker manages during a build can be set for a
# machine; those writes are discarded with the mount.
FROM tools AS disk
ARG DISK_SIZE=40G
RUN --mount=type=bind,from=guest,target=/rootfs,rw \
    set -e \
    && ln -sf ../run/systemd/resolve/stub-resolv.conf /rootfs/etc/resolv.conf \
    && echo fresh-machine >/rootfs/etc/hostname \
    && printf '127.0.0.1 localhost\n::1 localhost\n127.0.1.1 fresh-machine\n' >/rootfs/etc/hosts \
    && : >/rootfs/etc/machine-id \
    && printf '/dev/vda / ext4 rw,relatime 0 1\n' >/rootfs/etc/fstab \
    && mkdir /out \
    && cp /rootfs/boot/vmlinuz-linux /out/vmlinuz \
    && cp /rootfs/boot/initramfs-linux.img /out/initramfs.img \
    && mke2fs -q -t ext4 -L fresh-machine -d /rootfs /out/disk.raw "$DISK_SIZE" \
    && qemu-img convert -O qcow2 /out/disk.raw /out/disk.qcow2 \
    && rm /out/disk.raw

FROM scratch AS image
COPY --from=disk /out/ /
