# Sourced by install.sh before it stops services or unloads drivers.
stage_ad102_firmware() (
  set -euo pipefail
  local pci=$1 sources=$2 firmware=$3 params=$4
  local target='*' native=1 runtime=1 bringup=0 arg dev id ada=0
  local -a args
  read -r -a args <<< "${params//$'\n'/ }"
  for arg in "${args[@]}"; do
    case "$arg" in
      pci[-_]target=*) target=${arg#*=} ;;
      runtime[-_]engines=*) runtime=${arg#*=} ;;
      bringup=*) bringup=${arg#*=} ;;
      ga10x[-_]gsp=*) native=${arg#*=} ;;
    esac
  done
  case "${native,,}" in 0|n|no|false|off) return 0 ;; esac
  if [[ $bringup =~ ^(0+|0[xX]0+)$ ]]; then
    case "${runtime,,}" in 0|n|no|false|off) return 0 ;; esac
  fi
  for dev in "$pci"/*; do
    [[ -r "$dev/vendor" && -r "$dev/class" && -r "$dev/device" ]] || continue
    [[ "$target" == '*' || ",$target," == *",${dev##*/},"* ]] || continue
    [[ $(<"$dev/vendor") == 0x10de && $(<"$dev/class") == 0x03* ]] || continue
    id=$(<"$dev/device")
    # AD102, AD103, AD104, AD106 and AD107 all request nvidia/ad102/gsp/.
    case "$id" in 0x26[89a-f]?|0x27??|0x28??) ada=1; break ;; esac
  done
  (( ada )) || return 0

  local dest="$firmware/nvidia/ad102/gsp" name obj stage publish=''
  local release=${KREL:-$(uname -r)}
  local -a missing=() candidates=()
  # request_firmware searches updates and release-specific directories first.
  # The driver also accepts the scrubber under the older sec2 directory.
  firmware_present() {
    local part=$1 root dir
    local -a dirs=(nvidia/ad102/gsp)
    [[ "$part" != scrubber-580.bin ]] || dirs+=(nvidia/ad102/sec2)
    for root in "$firmware/updates/$release" "$firmware/updates" "$firmware/$release" "$firmware"; do
      for dir in "${dirs[@]}"; do
        [[ -f "$root/$dir/$part" || -f "$root/$dir/$part.zst" || -f "$root/$dir/$part.xz" ]] && return 0
      done
    done
    return 1
  }
  for name in bootloader-580.bin booter_load-580.bin booter_unload-580.bin scrubber-580.bin; do
    firmware_present "$name" || missing+=("$name")
  done
  (( ${#missing[@]} )) || return 0
  if [[ -n ${GSP_RM_OBJECT:-} ]]; then
    candidates=("$GSP_RM_OBJECT")
  else
    candidates=("$sources"/nvidia*580.178.04/{kernel-open/nvidia,nvidia}/nv-kernel.o_binary)
  fi
  local extractor=tools/extract_gsp_boot_ucode.py input out
  local -a reader=()
  stage=$(mktemp -d /tmp/nvdriver-ad102.XXXXXXXX)
  trap 'rm -rf -- "$stage"; if [[ -n "$publish" ]]; then sudo rm -rf -- "$publish"; fi' EXIT
  out=$stage
  if (( EUID == 0 )); then
    # A root-run installer may live under /root. Give only the parser inputs
    # and its output directory to an unprivileged process.
    reader=(setpriv --reuid=nobody --regid="$(id -g nobody)" --clear-groups --no-new-privs)
    out=$stage/out
    install -d -m 0700 -o nobody "$out"
    install -m 0444 "$extractor" "$stage/extract.py"
    extractor=$stage/extract.py
    chmod 0711 "$stage"
  fi
  for obj in "${candidates[@]}"; do
    [[ -r "$obj" ]] || continue
    input=$obj
    if (( EUID == 0 )); then
      input=$stage/nv-kernel.o_binary
      install -m 0400 -o nobody "$obj" "$input"
    fi
    if "${reader[@]}" python3 -I "$extractor" --chip ad102 --rm-object "$input" --out-dir "$out"; then
      # Publish complete files with a no-replace link on the destination filesystem.
      [[ -d "$dest" ]] || sudo install -d -m 0755 "$dest"
      publish=$(sudo mktemp -d "$dest/.nvdriver-XXXXXXXX")
      for name in "${missing[@]}"; do
        # Open parser output as its writer, including on a root-run install.
        "${reader[@]}" cat -- "$out/ad102/gsp/$name" | sudo tee -- "$publish/$name" >/dev/null
        sudo chmod 0644 "$publish/$name"
      done
      for name in "${missing[@]}"; do
        firmware_present "$name" && continue
        sudo ln -T -- "$publish/$name" "$dest/$name" || [[ -f "$dest/$name" ]] || return 1
      done
      return 0
    fi
  done
  echo 'Missing Ada firmware. Set GSP_RM_OBJECT to kernel-open/nvidia/nv-kernel.o_binary from the 580.178.04 open-kernel package.' >&2
  return 1
)
