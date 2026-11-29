#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

if [[ $# != 3 ]]; then
  echo "usage: $0 BASE_SERVICE_RPM UPGRADE_SERVICE_RPM SERIAL_LOG" >&2
  echo "       $0 --dnf FIXTURE_DIR SERIAL_LOG" >&2
  echo "       $0 --desktop FIXTURE_DIR SERIAL_LOG" >&2
  exit 2
fi

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
memory=2048
disk_size=()
case "$1" in
  --dnf)
    fixtures=$(realpath -e -- "$2")
    vm_timeout=30m
    ;;
  --desktop)
    fixtures=$(realpath -e -- "$2")
    # Installing the Workstation environment takes longer under ARM emulation.
    vm_timeout=90m
    memory=4096
    disk_size=(24G)
    ;;
  *)
    base=$(realpath -e -- "$1")
    upgrade=$(realpath -e -- "$2")
    vm_timeout=20m
    ;;
esac
serial=$(realpath -m -- "$3")
host_arch=$(uname -m)
arch=${FEDORA_VM_ARCH:-$host_arch}
cache=$root/target/fedora-lifecycle
mkdir -p -- "$cache" "$(dirname -- "$serial")"
work=$(mktemp -d "$cache/guest.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

# Fedora Cloud 45 Generic 45-1.4 release checksums from fedoraproject.org.
case "$arch" in
  aarch64)
    checksum=1632acc8bc14d45b6c9596a0acc71b070d3748d1abdcf1a519be5c983bb0286c
    machine=virt
    cp /usr/share/AAVMF/AAVMF_VARS.fd "$work/AAVMF_VARS.fd"
    firmware=(-drive "if=pflash,format=raw,readonly=on,file=/usr/share/AAVMF/AAVMF_CODE.fd"
              -drive "if=pflash,format=raw,file=$work/AAVMF_VARS.fd")
    ;;
  x86_64)
    checksum=50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0
    machine=q35
    cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/OVMF_VARS.fd"
    firmware=(-drive "if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd"
              -drive "if=pflash,format=raw,file=$work/OVMF_VARS.fd")
    ;;
  *)
    echo "unsupported Fedora VM architecture: $arch" >&2
    exit 2
    ;;
esac

image_name=Fedora-Cloud-Base-Generic-45-1.4.$arch.qcow2
image=$cache/$image_name
verify_image() {
  printf '%s  %s\n' "$checksum" "$1" | sha256sum --check --status
}
if [[ ! -f "$image" ]] || ! verify_image "$image"; then
  url=https://download.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/$arch/images/$image_name
  curl --proto '=https' --proto-redir '=https' --retry 3 --max-time 300 -fsSL "$url" -o "$work/base.qcow2"
  verify_image "$work/base.qcow2"
  mv "$work/base.qcow2" "$image"
fi

mkdir "$work/seed"
case "$1" in
  --dnf)
    cp -r -- "$fixtures" "$work/seed/fixtures"
    cp "$root/scripts/test-fedora-dnf.sh" "$work/seed"
    ;;
  --desktop)
    cp -r -- "$fixtures" "$work/seed/fixtures"
    cp "$root/scripts/"{check-reference.py,reference_versions.py,test-fedora-desktop.sh} "$work/seed"
    cp "$root/desktop/tests/"{fedora_desktop_smoke.py,smoke.py} "$work/seed"
    cp "$root/client/e2e/fixtures/test-pattern.webm" "$work/seed"
    ffmpeg -nostdin -hide_banner -loglevel error -i "$work/seed/test-pattern.webm" \
      -c:v libx264 -preset ultrafast -profile:v baseline -pix_fmt yuv420p \
      -c:a aac -movflags +faststart "$work/seed/test-pattern.mp4"
    ;;
  *)
    cp -- "$base" "$work/seed/base.rpm"
    cp -- "$upgrade" "$work/seed/upgrade.rpm"
    cp "$root/scripts/test-fedora-service.sh" "$work/seed"
    ;;
esac
printf 'instance-id: torrplay-fedora-test\nlocal-hostname: torrplay-fedora-test\n' > "$work/seed/meta-data"
cat > "$work/seed/user-data" <<'GUEST'
#!/usr/bin/env bash
set -euo pipefail
exec >/dev/console 2>&1
trap 'systemctl --no-block poweroff' EXIT
mount -o ro LABEL=cidata /mnt
if [[ -f /mnt/test-fedora-dnf.sh ]]; then
  bash /mnt/test-fedora-dnf.sh /mnt/fixtures
elif [[ -f /mnt/test-fedora-desktop.sh ]]; then
  bash /mnt/test-fedora-desktop.sh /mnt/fixtures
else
  dnf -y install firewalld-filesystem
  printf '\n'
  bash /mnt/test-fedora-service.sh /mnt/base.rpm /mnt/upgrade.rpm
fi
echo TORRPLAY_FEDORA_VM_CHECKS_COMPLETE
GUEST
genisoimage -quiet -volid cidata -rock -joliet -output "$work/seed.iso" "$work/seed"
qemu-img create -f qcow2 -F qcow2 -b "$image" "$work/guest.qcow2" "${disk_size[@]}"

if [[ $host_arch == "$arch" && -r /dev/kvm && -w /dev/kvm ]]; then
  accel=kvm
  cpu=host
elif [[ $arch == aarch64 ]]; then
  # Keep the emulated CPU independent of QEMU's evolving max model.
  accel=tcg
  cpu=cortex-a72
else
  accel=tcg
  cpu=max
fi
"qemu-system-$arch" --version
echo "Booting Fedora $arch on $host_arch using $accel and CPU $cpu"
if ! timeout "$vm_timeout" "qemu-system-$arch" -machine "$machine,accel=$accel" -cpu "$cpu" -smp 2 -m "$memory" \
    "${firmware[@]}" -display none -serial stdio -monitor none -no-reboot \
    -drive "if=virtio,format=qcow2,file=$work/guest.qcow2" \
    -drive "if=virtio,format=raw,readonly=on,file=$work/seed.iso" \
    -nic user,model=virtio-net-pci > "$serial" 2>&1 ||
    ! grep -qE $'^TORRPLAY_FEDORA_VM_CHECKS_COMPLETE\r?$' "$serial"; then
  tail -n 150 "$serial" >&2
  exit 1
fi
grep -E '^== |^Fedora (lifecycle and SELinux|signed DNF transaction|desktop playback and offline Help) checks passed\.' "$serial"
