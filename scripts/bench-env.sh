#!/usr/bin/env bash
# Prints as JSON the machine a benchmark runs on. Argument: the data directory,
# whose disk is the one reported.
set -euo pipefail

dir=${1:-.}

json() {
	local s=${1//\\/\\\\}
	s=${s//\"/\\\"}
	printf '"%s"' "${s//[$'\t\n\r']/ }"
}
field() { printf '  %s: %s,\n' "$(json "$1")" "$(json "$2")"; }
first() { "$@" 2>/dev/null | head -n 1 || true; }

# A btrfs subvolume shows as `/dev/x[/name]`.
source_dev=$(df --output=source "$dir" | tail -n 1)
source_dev=${source_dev%%\[*}
# The physical disk under a partition, LUKS or LVM volume.
disk_model=$(lsblk -nso TYPE,MODEL "$source_dev" 2>/dev/null |
	awk '$1 ~ /disk/ { $1 = ""; print substr($0, 2); exit }' || true)
governor=$(first cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor)

echo '{'
field date "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
field commit "$(git rev-parse --verify -q HEAD || echo unknown)"
field rustc "$(rustc --version)"
field kernel "$(uname -sr)"
field cpu "$(awk -F ': ' '/^model name/ { print $2; exit }' /proc/cpuinfo)"
field cpus "$(nproc)"
field memory_kib "$(awk '/^MemTotal/ { print $2 }' /proc/meminfo)"
field governor "${governor:-unknown}"
field filesystem "$(df --output=fstype "$dir" | tail -n 1)"
field disk_device "$source_dev"
field disk_free_kib "$(df --output=avail -k "$dir" | tail -n 1 | tr -d ' ')"
printf '  "disk_model": %s\n' "$(json "${disk_model:-unknown}")"
echo '}'
