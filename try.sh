#!/usr/bin/env bash
set -euo pipefail

REPO="zennbuilds/kanso-lab"
BIN_DIR="${HOME}/.local/bin"
BIN_PATH="${BIN_DIR}/kanso-try"

mkdir -p "${BIN_DIR}"

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Linux:x86_64)              printf 'x86_64-unknown-linux-gnu' ;;
    Linux:aarch64|Linux:arm64) printf 'aarch64-unknown-linux-gnu' ;;
    Darwin:arm64)              printf 'aarch64-apple-darwin' ;;
    Darwin:x86_64)             printf 'x86_64-apple-darwin' ;;
    *)                         return 1 ;;
  esac
}

install_from_release() {
  local target version url tmpdir
  target="$(detect_target)" || return 1
  command -v curl >/dev/null 2>&1 || return 1
  command -v tar >/dev/null 2>&1 || return 1

  version="${KANSO_TRY_VERSION:-latest}"
  if [[ "${version}" == "latest" ]]; then
    url="https://github.com/${REPO}/releases/latest/download/kanso-try-${target}.tar.gz"
  else
    url="https://github.com/${REPO}/releases/download/${version}/kanso-try-${target}.tar.gz"
  fi

  tmpdir="$(mktemp -d)"
  trap 'rm -rf "${tmpdir}"' RETURN
  if curl -fsSL "${url}" -o "${tmpdir}/kanso-try.tar.gz" 2>/dev/null; then
    tar -xzf "${tmpdir}/kanso-try.tar.gz" -C "${tmpdir}"
    install -m 755 "${tmpdir}/kanso-try" "${BIN_PATH}"
    return 0
  fi
  return 1
}

install_from_source() {
  local script_path script_dir
  script_path="${BASH_SOURCE[0]:-}"
  if [[ -n "${script_path}" ]]; then
    script_dir="$(cd "$(dirname "${script_path}")" && pwd)"
    if [[ -f "${script_dir}/Cargo.toml" ]] && command -v cargo >/dev/null 2>&1; then
      echo "Building kanso-try from local checkout..."
      cargo build --release --bin kanso-try --manifest-path "${script_dir}/Cargo.toml"
      install -m 755 "${script_dir}/target/release/kanso-try" "${BIN_PATH}"
      return 0
    fi
  fi
  if command -v cargo >/dev/null 2>&1; then
    echo "Installing kanso-try from GitHub source via cargo..."
    cargo install --git "https://github.com/${REPO}.git" --bin kanso-try --root "${HOME}/.local" --locked
    return 0
  fi
  return 1
}

if [[ "${KANSO_TRY_FROM_SOURCE:-0}" == "1" ]]; then
  install_from_source
elif ! install_from_release; then
  install_from_source || {
    echo "error: could not download a prebuilt kanso-try binary and cargo is not installed." >&2
    echo "Install Rust from https://rustup.rs/ or download a binary from https://github.com/${REPO}/releases" >&2
    exit 1
  }
fi

echo ""
echo "Installed kanso-try to ${BIN_PATH}"
case ":${PATH}:" in
  *":${BIN_DIR}:"*)
    echo "Next time you want to open your Kanso OS VM (or try live again),"
    echo "just open a terminal and run: kanso-try"
    ;;
  *)
    echo "Add ${BIN_DIR} to your PATH so you can run \`kanso-try\` from any terminal."
    echo "Until then, you can relaunch anytime with: ${BIN_PATH}"
    ;;
esac
echo ""

# Re-attach stdin to the controlling terminal when invoked via `curl ... | bash`.
if [[ ! -t 0 ]] && ( : </dev/tty ) 2>/dev/null; then
  exec "${BIN_PATH}" "$@" </dev/tty
fi
exec "${BIN_PATH}" "$@"
