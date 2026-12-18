#!/data/data/com.termux/files/usr/bin/bash
# Quick install NekoRouter untuk Termux.
#
# Trio dist/VERSION + dist/SHA256SUMS.txt + dist/nekorouter-arm64
# di-commit CI dalam satu commit atomik. Installer mengunduh ketiganya,
# memverifikasi hash VERSION dan binary, menolak downgrade, dan
# fail-closed bila versi tidak bisa dipastikan. Hash tidak disimpan mati
# di script ini; bila CDN raw menyajikan campuran versi sesaat, trio
# diunduh ulang utuh.
#
# Server lama hanya dihentikan bila identitasnya terverifikasi penuh dari
# pidfile DATA_DIR/server.pid (format JSON baru atau "pid port" lama):
# pid hidup non-zombie, start_time STRING JSON, /proc/pid/exe persis binary
# folder install ini, argv persis (tanpa argumen atau tepat "serve"),
# port, data_dir, dan SEMUA socket listen PORT (127.0.0.1, 0.0.0.0, ::1,
# [::], v4-mapped) yang inode-nya dimiliki fd pid itu. Identitas yang sama
# diverifikasi ulang sesaat sebelum kill, sesudah unduhan+backup. Proses
# lain, listener asing, server baru/PID reuse, dan pidfile tidak cocok
# tidak pernah dibunuh.
# Lantai anti-downgrade = maksimum versi pidfile, file VERSION, dan health
# server jalan; health tidak terbaca saat server jalan = fail-closed.
# Versi backup terikat isi binary DISK yang disalin ke .bak, bukan proses
# yang jalan: file VERSION di samping binary adalah otoritasnya; bila
# VERSION tidak ada dan server jalan, versi health hanya boleh dipakai
# bila hash binary disk persis hash /proc/<pid>/exe proses berjalan,
# selain itu fail-closed sebelum stop. Versi wajib semver exact X.Y.Z
# (tanpa prerelease/build). Binary unduhan wajib ELF64 aarch64
# (e_machine 183) sebelum replace. Sesudah sukses, binary+VERSION lama
# disimpan sebagai .bak/VERSION.bak plus metadata rollback
# DATA_DIR/update-backup.json {version,sha256,exe,bak} mode 600;
# installer tidak auto-start.
set -u

BASE="https://raw.githubusercontent.com/daoischain-bot/nekorouter/main/dist"
RETRY_HINT="curl -fsSL https://raw.githubusercontent.com/daoischain-bot/nekorouter/main/install.sh | bash"

if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
  C_OK="$(printf '\033[1;32m')"; C_ERR="$(printf '\033[1;31m')"
  C_AMBER="$(printf '\033[1;38;5;208m')"; C_DIM="$(printf '\033[2m')"
  C_OFF="$(printf '\033[0m')"
else
  C_OK=""; C_ERR=""; C_AMBER=""; C_DIM=""; C_OFF=""
fi

# ---------- state untuk trap cleanup ----------
LOCK_DIR=""; LOCK_TOKEN=""; LOCK_START=""; LOCK_HELD=0
TMP_BIN=""; TMP_SUMS=""; TMP_VER=""; TMP_VERFILE=""; TMP_VERBAK=""
TMP_METADATA=""
BACKUP_BIN=""; BACKUP_VER=""; REPLACING=0; HAD_BIN=0; HAD_VERFILE=0
KEEP_BACKUP=0; INSTALL_SUCCEEDED=0
DIR=""; BIN=""; VERFILE=""

fsync_path() {
  # fsync file atau direktori. File: dd coreutils (cepat, ada di Termux).
  # Direktori: perl lalu python3, terakhir sync global.
  if [ -f "$1" ] && command -v dd >/dev/null 2>&1; then
    dd if=/dev/null of="$1" conv=notrunc,fsync status=none 2>/dev/null
  elif command -v perl >/dev/null 2>&1; then
    perl -e 'open(my $fh, "<", $ARGV[0]) or exit 1; $fh->sync() or exit 1; close($fh)' "$1" 2>/dev/null
  elif command -v python3 >/dev/null 2>&1; then
    python3 - "$1" <<'PYEOF' 2>/dev/null
import os, sys
fd = os.open(sys.argv[1], os.O_RDONLY)
try:
    os.fsync(fd)
finally:
    os.close(fd)
PYEOF
  elif [ -f "$1" ]; then
    dd if=/dev/null of="$1" conv=notrunc,fsync status=none 2>/dev/null
  else
    sync
  fi
}

json_escape() {
  printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
}
file_size() { wc -c < "$1" 2>/dev/null | tr -d ' '; }

# sha256_of FILE -> hash lowercase 64 hex, gagal bila tidak terbaca atau
# output tidak persis format hash. Dipakai mengikat versi backup ke isi
# binary disk/.bak dan membuktikan disk == exe proses berjalan.
sha256_of() {
  _h="$(sha256sum "$1" 2>/dev/null | cut -d' ' -f1)"
  # sha256sum mengawali baris dengan "\" bila nama file mengandung
  # backslash/newline; hash-nya tetap field pertama sesudah itu.
  _h="${_h#\\}"
  case "$_h" in ''|*[!0-9a-f]*) return 1 ;; esac
  [ "${#_h}" -eq 64 ] || return 1
  printf '%s' "$_h"
}

# json_get_typed FILE KEY string|number|any -> nilai, kosong bila tipe
# tidak persis. Kontrak Rust: start_time pidfile/owner lock adalah STRING
# JSON (src/cli.rs as_str), pid/port/created angka. Angka untuk start_time
# ditolak, bukan diterima diam-diam.
json_get_typed() {
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$1" "$2" "$3" <<'PYEOF' 2>/dev/null
import json, sys
try:
    with open(sys.argv[1], "rb") as fh:
        data = json.loads(fh.read(65536).decode("utf-8"))
    val = data[sys.argv[2]]
    want = sys.argv[3]
    if want == "string" and not isinstance(val, str):
        sys.exit(1)
    if want == "number" and (isinstance(val, bool) or not isinstance(val, int)):
        sys.exit(1)
    if want == "any" and (isinstance(val, bool) or not isinstance(val, (str, int))):
        sys.exit(1)
    sys.stdout.write(str(val))
except Exception:
    sys.exit(1)
PYEOF
  elif command -v perl >/dev/null 2>&1; then
    perl -MJSON::PP -MB -e '
      local $/; open(my $fh, "<", $ARGV[0]) or exit 1;
      my $raw = <$fh>; close($fh);
      my $d = eval { decode_json($raw) } or exit 1;
      my $v = $d->{$ARGV[1]};
      exit 1 if !defined $v || ref $v;
      my $flags = B::svref_2object(\$v)->FLAGS;
      my $is_str = ($flags & B::SVp_POK) ? 1 : 0;
      exit 1 if $ARGV[2] eq "string" && !$is_str;
      exit 1 if $ARGV[2] eq "number" && $is_str;
      print $v;' "$1" "$2" "$3" 2>/dev/null
  else
    # Fallback tanpa python/perl: cukup untuk JSON datar yang kita dan
    # binary tulis. String wajib berquote, angka wajib tanpa quote.
    _v=""
    if [ "$3" != "number" ]; then
      _v="$(sed -n "s/.*\"$2\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$1" 2>/dev/null | head -n 1)"
      if [ "$3" = "string" ]; then printf '%s' "$_v"; return 0; fi
    fi
    if [ -z "$_v" ]; then
      _v="$(sed -n "s/.*\"$2\"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p" "$1" 2>/dev/null | head -n 1)"
    fi
    printf '%s' "$_v"
  fi
}
json_get() { json_get_typed "$1" "$2" any; }

# json_assignments FILE VAR=key:type ... -> cetak assignment shell aman
# (shlex-quote) untuk di-eval pemanggil; tipe salah/tidak ada = kosong.
# Satu proses parser untuk semua field, bukan satu per field.
json_assignments() {
  _ja_file="$1"; shift
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$_ja_file" "$@" <<'PYEOF' 2>/dev/null
import json, shlex, sys
try:
    with open(sys.argv[1], "rb") as fh:
        data = json.loads(fh.read(65536).decode("utf-8"))
    if not isinstance(data, dict):
        data = {}
except Exception:
    data = {}
for spec in sys.argv[2:]:
    var, rest = spec.split("=", 1)
    key, want = rest.rsplit(":", 1)
    val = data.get(key)
    ok = (want == "string" and isinstance(val, str)) or \
         (want == "number" and isinstance(val, int)
          and not isinstance(val, bool))
    print("%s=%s" % (var, shlex.quote(str(val) if ok else "")))
PYEOF
  elif command -v perl >/dev/null 2>&1; then
    # shellcheck disable=SC1003 # escape quote untuk assignment shell
    perl -MJSON::PP -MB -e '
      my $file = shift @ARGV;
      local $/; my $d = {};
      if (open(my $fh, "<", $file)) {
        my $raw = <$fh>; close($fh);
        my $parsed = eval { decode_json($raw) };
        $d = $parsed if ref $parsed eq "HASH";
      }
      for my $spec (@ARGV) {
        my ($var, $rest) = split(/=/, $spec, 2);
        my ($key, $want) = $rest =~ /^(.*):(string|number)$/;
        my $v = $d->{$key};
        my $ok = 0;
        if (defined $v && !ref $v) {
          my $is_str = (B::svref_2object(\$v)->FLAGS & B::SVp_POK) ? 1 : 0;
          $ok = ($want eq "string" && $is_str)
             || ($want eq "number" && !$is_str);
        }
        my $out = $ok ? "$v" : "";
        $out =~ s/'\''/'\''\\'\'\''/g;
        print "$var='\''$out'\''\n";
      }' "$_ja_file" "$@"
  else
    for _ja_spec in "$@"; do
      _ja_var="${_ja_spec%%=*}"; _ja_rest="${_ja_spec#*=}"
      _ja_key="${_ja_rest%:*}"; _ja_type="${_ja_rest##*:}"
      _ja_val="$(json_get_typed "$_ja_file" "$_ja_key" "$_ja_type")"
      printf '%s=%q\n' "$_ja_var" "$_ja_val"
    done
  fi
}

restore_lock_dir() {
  # Kembalikan lock yang terlanjur dipindah (ternyata milik proses lain)
  # ke LOCK_DIR. Jangan pernah menghapusnya.
  _moved="$1"; _i=0
  while [ "$_i" -lt 25 ]; do
    if [ ! -e "$LOCK_DIR" ] && [ ! -L "$LOCK_DIR" ] \
       && mv "$_moved" "$LOCK_DIR" 2>/dev/null; then
      fsync_path "$DATA_DIR" 2>/dev/null || true
      return 0
    fi
    sleep 0.1; _i=$((_i + 1))
  done
  printf 'PERINGATAN: lock operasi proses lain tertinggal di %s, tidak dihapus.\n' \
    "$_moved" >&2
  return 1
}

release_lock() {
  [ "$LOCK_HELD" = "1" ] || return 0
  LOCK_HELD=0
  [ -n "$LOCK_DIR" ] && [ -d "$LOCK_DIR" ] && [ ! -L "$LOCK_DIR" ] || return 0
  # Anti-TOCTOU: rename ke nama unik dulu, verifikasi owner yang benar-benar
  # dipindah adalah kita (token+pid+start_time), baru hapus. Bila ternyata
  # lock segar proses lain, kembalikan utuh.
  _trash="$DATA_DIR/.operation.lock.release.$$.${LOCK_TOKEN:-$$}"
  if mv "$LOCK_DIR" "$_trash" 2>/dev/null; then
    _tok=""; _pid=""; _start=""
    eval "$(json_assignments "$_trash/owner.json" \
      _tok=token:string _pid=pid:number _start=start_time:string)"
    if [ "$_tok" = "$LOCK_TOKEN" ] && [ "$_pid" = "$$" ] \
       && [ "$_start" = "$LOCK_START" ]; then
      rm -f "$_trash/owner.json" 2>/dev/null
      rmdir "$_trash" 2>/dev/null
      fsync_path "$DATA_DIR" 2>/dev/null || true
    else
      restore_lock_dir "$_trash" || true
    fi
  fi
}

cleanup() {
  _rc=$?
  # Bila mati di tengah replace dan binary hilang, pulihkan backup dulu.
  if [ "$REPLACING" = "1" ] && [ -n "$BACKUP_BIN" ] && [ -f "$BACKUP_BIN" ] \
     && [ ! -e "$BIN" ] && [ ! -L "$BIN" ]; then
    mv "$BACKUP_BIN" "$BIN" 2>/dev/null || true
    if [ -n "$BACKUP_VER" ] && [ -f "$BACKUP_VER" ] && [ ! -e "$VERFILE" ]; then
      mv "$BACKUP_VER" "$VERFILE" 2>/dev/null || true
    fi
  fi
  for _f in "$TMP_BIN" "$TMP_SUMS" "$TMP_VER" "$TMP_VERFILE" "$TMP_VERBAK" \
            "$TMP_METADATA"; do
    [ -n "$_f" ] && rm -f "$_f" 2>/dev/null
  done
  # Backup sementara hanya dibuang bila install gagal sebelum replace /
  # pemulihan berhasil dan binary lama utuh. Sesudah sukses backup sudah
  # dipindah ke .bak (BACKUP_BIN dikosongkan) dan tidak pernah dibuang di
  # sini; bila pemulihan/persist gagal KEEP_BACKUP menjaga file-nya.
  if [ "$KEEP_BACKUP" != "1" ] && [ "$INSTALL_SUCCEEDED" != "1" ] \
     && [ -n "$BACKUP_BIN" ] && [ -f "$BIN" ] && [ ! -L "$BIN" ]; then
    rm -f "$BACKUP_BIN" 2>/dev/null
    [ -n "$BACKUP_VER" ] && rm -f "$BACKUP_VER" 2>/dev/null
  fi
  release_lock
  exit "$_rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  printf '%sGAGAL:%s %s\n' "$C_ERR" "$C_OFF" "$1" >&2
  if [ -n "${2:-}" ]; then
    printf '%s%s%s\n' "$C_DIM" "$2" "$C_OFF" >&2
  else
    printf '%sCoba lagi: %s%s\n' "$C_DIM" "$RETRY_HINT" "$C_OFF" >&2
  fi
  exit 1
}

# ---------- validasi env ----------
[ -n "${HOME:-}" ] || fail "HOME tidak diset, tidak tahu folder install."
case "$HOME" in
  /*) ;;
  *) fail "HOME harus path absolut: $HOME" ;;
esac
DIR="$HOME/nekorouter"
BIN="$DIR/nekorouter"
VERFILE="$DIR/VERSION"

PORT="${PORT-20128}"
case "$PORT" in
  ''|*[!0-9]*) fail "PORT tidak valid: '$PORT' (harus angka 1-65535)." ;;
esac
case "$PORT" in
  0*) fail "PORT tidak valid: '$PORT' (harus angka 1-65535)." ;;
esac
if [ "${#PORT}" -gt 5 ] || [ "$PORT" -lt 1 ] || [ "$PORT" -gt 65535 ]; then
  fail "PORT tidak valid: '$PORT' (harus angka 1-65535)."
fi

DATA_DIR_SET=0; [ -n "${DATA_DIR+x}" ] && DATA_DIR_SET=1
DATA_DIR="${DATA_DIR-$HOME/.nekorouter}"
case "$DATA_DIR" in
  /*) ;;
  *) fail "DATA_DIR harus path absolut: '$DATA_DIR'." ;;
esac
case "$DATA_DIR" in
  /|"$HOME"|"$DIR")
    fail "DATA_DIR tidak aman: '$DATA_DIR'." ;;
esac
if printf '%s' "$DATA_DIR" | grep '[[:cntrl:]]' >/dev/null; then
  fail "DATA_DIR mengandung karakter kontrol."
fi

canonical() {
  # Path absolut ternormalisasi; readlink -f coreutils (Termux ada),
  # fallback python3, terakhir apa adanya.
  if command -v readlink >/dev/null 2>&1; then
    _c="$(readlink -f "$1" 2>/dev/null)" && [ -n "$_c" ] && { printf '%s' "$_c"; return 0; }
  fi
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$1" 2>/dev/null && return 0
  fi
  printf '%s' "$1"
}


# ---------- migrasi nama lama 9router-termux -> nekorouter ----------
# Data lama ~/.9router-termux dan folder ~/9router-termux dipindah ke
# nama baru hanya bila data baru belum ada. Server lama dihentikan lewat
# perintah stop binary lama sendiri (identitas terverifikasi di sana);
# gagal stop = fail-closed, tidak ada yang dipindah. Backup pengaman
# data lama dibuat sebelum pindah dan tidak dihapus installer.
# DATA_DIR eksplisit dari env tidak pernah dimigrasi.
LEGACY_DIR="$HOME/9router-termux"
LEGACY_BIN="$LEGACY_DIR/9router-termux"
LEGACY_DATA="$HOME/.9router-termux"
if [ "$DATA_DIR_SET" -eq 0 ] && [ -d "$LEGACY_DATA" ] && [ ! -L "$LEGACY_DATA" ]; then
  if [ -e "$DATA_DIR/data.sqlite" ]; then
    fail "data lama $LEGACY_DATA dan data baru $DATA_DIR sama-sama ada. Installer tidak menggabungkan atau menghapus keduanya. Pindahkan salah satu manual, lalu ulangi."
  fi
  if [ -x "$LEGACY_BIN" ]; then
    if ! DATA_DIR="$LEGACY_DATA" PORT="$PORT" "$LEGACY_BIN" stop; then
      fail "server lama tidak bisa dihentikan terverifikasi. Data lama tidak dipindah. Stop manual dari folder lama, lalu ulangi install ini."
    fi
  elif [ -e "$LEGACY_DATA/server.pid" ]; then
    fail "pidfile server lama ada tapi binary lama $LEGACY_BIN tidak ada. Data lama tidak dipindah. Pastikan server lama berhenti, hapus pidfile basi manual, lalu ulangi."
  fi
  _mig_backup="$HOME/.nekorouter-migration-backup-$(date +%Y%m%d%H%M%S)"
  [ -e "$_mig_backup" ] && _mig_backup="$_mig_backup-$$"
  cp -R "$LEGACY_DATA" "$_mig_backup" \
    || fail "backup pengaman data lama gagal dibuat di $_mig_backup. Data lama tidak dipindah."
  chmod -R go-rwx "$_mig_backup" 2>/dev/null || true
  chmod 700 "$_mig_backup" 2>/dev/null || true
  if [ -d "$DATA_DIR" ]; then
    rmdir "$DATA_DIR" 2>/dev/null \
      || fail "folder data baru $DATA_DIR sudah ada dan tidak kosong. Data lama tidak dipindah."
  fi
  mv "$LEGACY_DATA" "$DATA_DIR" \
    || fail "memindah data lama ke $DATA_DIR gagal. Backup pengaman ada di $_mig_backup."
  chmod 700 "$DATA_DIR" 2>/dev/null || true
  # Metadata rollback menunjuk exe lama; sesuaikan ke path baru.
  if [ -f "$DATA_DIR/update-backup.json" ] && [ ! -L "$DATA_DIR/update-backup.json" ]; then
    sed -i "s|$LEGACY_DIR/9router-termux|$DIR/nekorouter|g" "$DATA_DIR/update-backup.json" 2>/dev/null || true
  fi
  rm -f "$DATA_DIR/server.pid"
  printf '%sData lama dimigrasi ke %s (backup pengaman: %s).%s\n' "$C_OK" "$DATA_DIR" "$_mig_backup" "$C_OFF"
  printf '%sBila install sesudah ini gagal, jalankan binary lama dengan: DATA_DIR=%s %s/nekorouter%s\n' "$C_DIM" "$DATA_DIR" "$DIR" "$C_OFF"
fi
if [ -d "$LEGACY_DIR" ] && [ ! -L "$LEGACY_DIR" ] && [ ! -e "$BIN" ]; then
  # Folder install lama dipindah utuh supaya binary dan VERSION lama
  # tetap jadi lantai anti-downgrade dan bahan rollback.
  if [ -d "$DIR" ]; then rmdir "$DIR" 2>/dev/null || true; fi
  if [ ! -e "$DIR" ] && mv "$LEGACY_DIR" "$DIR" 2>/dev/null; then
    [ -e "$DIR/9router-termux" ] && mv "$DIR/9router-termux" "$BIN"
    [ -e "$DIR/9router-termux.bak" ] && mv "$DIR/9router-termux.bak" "$BIN.bak"
    printf '%sFolder install lama dimigrasi ke %s.%s\n' "$C_OK" "$DIR" "$C_OFF"
  else
    printf '%sFolder lama %s dibiarkan, tidak dihapus. Install lanjut ke %s.%s\n' "$C_DIM" "$LEGACY_DIR" "$DIR" "$C_OFF"
  fi
fi

mkdir -p "$DIR" || fail "tidak bisa membuat folder $DIR"
[ -L "$DIR" ] && fail "$DIR adalah symlink, tolak demi keamanan. Pindahkan dulu."
if [ ! -d "$DATA_DIR" ]; then
  mkdir -p "$DATA_DIR" || fail "tidak bisa membuat DATA_DIR $DATA_DIR"
  chmod 700 "$DATA_DIR" 2>/dev/null || true
fi
DATA_DIR="$(canonical "$DATA_DIR")"
DIR_CANON="$(canonical "$DIR")"
BIN_CANON="$DIR_CANON/nekorouter"

command -v sha256sum >/dev/null 2>&1 \
  || fail "sha256sum tidak ada. Install dulu: pkg install coreutils"
command -v od >/dev/null 2>&1 \
  || fail "od tidak ada (cek ELF aarch64). Install dulu: pkg install coreutils"
DOWNLOADER=""
if command -v curl >/dev/null 2>&1; then DOWNLOADER="curl";
elif command -v wget >/dev/null 2>&1; then DOWNLOADER="wget";
else fail "curl/wget tidak ada. Install dulu: pkg install curl"; fi
if [ "$DOWNLOADER" = "wget" ]; then
  # Batas ukuran wget ditegakkan selama unduh via pipeline head -c, dan
  # batas waktu total via timeout; keduanya wajib ada.
  if ! command -v timeout >/dev/null 2>&1 || ! command -v head >/dev/null 2>&1; then
    fail "timeout/head tidak ada untuk batas unduhan wget. Install dulu: pkg install coreutils"
  fi
fi

# ---------- operation lock (protokol sama dengan binary Rust) ----------
proc_start_time() {
  # Field 22 /proc/pid/stat; comm bisa mengandung spasi/kurung.
  sed 's/^.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $20}'
}
proc_state() {
  sed 's/^.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $1}'
}
pid_alive() {
  [ -d "/proc/$1" ] || return 1
  _st="$(proc_state "$1")"
  [ -n "$_st" ] && [ "$_st" != "Z" ] && [ "$_st" != "X" ]
}

# Owner lock valid persis kontrak Rust (src/cli.rs read_lock_owner):
# pid angka, start_time STRING digit, exe string absolut, op pola aman,
# created angka, token string 16-128 [A-Za-z0-9_-].
OWNER_PID=""; OWNER_START=""; OWNER_EXE=""; OWNER_OP=""; OWNER_TOKEN=""
read_lock_owner() {
  OWNER_PID=""; OWNER_START=""; OWNER_EXE=""; OWNER_OP=""; OWNER_TOKEN=""
  _ocreated=""
  _owner_file="$1/owner.json"
  [ -f "$_owner_file" ] && [ ! -L "$_owner_file" ] || return 1
  _osz="$(file_size "$_owner_file")"
  case "$_osz" in ''|*[!0-9]*) return 1 ;; esac
  [ "$_osz" -gt 0 ] && [ "$_osz" -le 8192 ] || return 1
  eval "$(json_assignments "$_owner_file" \
    OWNER_PID=pid:number OWNER_START=start_time:string \
    OWNER_EXE=exe:string OWNER_OP=op:string \
    OWNER_TOKEN=token:string _ocreated=created:number)"
  case "$OWNER_PID" in ''|*[!0-9]*|0|0*) return 1 ;; esac
  case "$OWNER_START" in ''|*[!0-9]*) return 1 ;; esac
  case "$OWNER_EXE" in /*) ;; *) return 1 ;; esac
  case "$OWNER_OP" in ''|*[!A-Za-z0-9_-]*) return 1 ;; esac
  [ "${#OWNER_OP}" -le 64 ] || return 1
  case "$_ocreated" in ''|*[!0-9-]*) return 1 ;; esac
  case "$OWNER_TOKEN" in ''|*[!A-Za-z0-9_-]*) return 1 ;; esac
  [ "${#OWNER_TOKEN}" -ge 16 ] && [ "${#OWNER_TOKEN}" -le 128 ] || return 1
  return 0
}
lock_age_secs() {
  _mtime="$(stat -c %Y "$1" 2>/dev/null || stat -f %m "$1" 2>/dev/null)"
  case "$_mtime" in ''|*[!0-9]*) echo 0; return ;; esac
  _now="$(date +%s)"
  if [ "$_now" -gt "$_mtime" ]; then echo $((_now - _mtime)); else echo 0; fi
}
abort_lock_create() {
  # Gagal menulis owner sesudah mkdir: bersihkan lock kita sendiri saja
  # (direktori baru yang baru kita buat, belum ada pemilik lain di sana).
  rm -f "$LOCK_DIR/.owner.json.tmp.$$" "$LOCK_DIR/owner.json" 2>/dev/null
  rmdir "$LOCK_DIR" 2>/dev/null
  fsync_path "$DATA_DIR" 2>/dev/null || true
  LOCK_HELD=0
  fail "$1"
}

acquire_lock() {
  LOCK_DIR="$DATA_DIR/.operation.lock"
  LOCK_TOKEN="$(head -c 16 /dev/urandom 2>/dev/null | od -An -tx1 2>/dev/null | tr -d ' \n')"
  case "$LOCK_TOKEN" in ''|*[!0-9a-f]*)
    LOCK_TOKEN="$$-$(date +%s 2>/dev/null)-$RANDOM$RANDOM" ;;
  esac
  _tries=0
  while [ "$_tries" -lt 8 ]; do
    _tries=$((_tries + 1))
    if mkdir "$LOCK_DIR" 2>/dev/null; then
      chmod 700 "$LOCK_DIR" 2>/dev/null || true
      _exe="$(readlink "/proc/$$/exe" 2>/dev/null)"
      [ -n "$_exe" ] && _exe="$(canonical "$_exe")"
      case "$_exe" in /*) ;; *)
        abort_lock_create "tidak bisa menentukan exe installer untuk owner lock; lock dibersihkan." ;;
      esac
      LOCK_START="$(proc_start_time $$)"
      case "$LOCK_START" in ''|*[!0-9]*|0)
        abort_lock_create "tidak bisa membaca start_time installer untuk owner lock; lock dibersihkan." ;;
      esac
      _owner_tmp="$LOCK_DIR/.owner.json.tmp.$$"
      # start_time STRING JSON, persis kontrak Rust.
      if ! printf '{"pid":%s,"start_time":"%s","exe":"%s","op":"install","token":"%s","created":%s}\n' \
          "$$" "$LOCK_START" "$(json_escape "$_exe")" "$LOCK_TOKEN" "$(date +%s)" \
          > "$_owner_tmp"; then
        abort_lock_create "tidak bisa menulis owner lock di $LOCK_DIR; lock dibersihkan."
      fi
      chmod 600 "$_owner_tmp" 2>/dev/null || true
      if ! mv "$_owner_tmp" "$LOCK_DIR/owner.json"; then
        abort_lock_create "tidak bisa memasang owner lock; lock dibersihkan."
      fi
      LOCK_HELD=1
      fsync_path "$LOCK_DIR/owner.json" || true
      fsync_path "$LOCK_DIR" || true
      fsync_path "$DATA_DIR" || true
      return 0
    fi
    [ -L "$LOCK_DIR" ] && fail "$LOCK_DIR adalah symlink, tolak. Periksa manual, tidak ada yang diubah."
    [ -d "$LOCK_DIR" ] || fail "tidak bisa membuat lock $LOCK_DIR (izin folder?)."
    # Beri pemilik sah waktu menulis owner.json sesudah mkdir, kecuali
    # lock sudah tua (>=30 dtk, sama Rust: owner tak terbaca boleh direbut).
    if [ ! -f "$LOCK_DIR/owner.json" ] && [ "$(lock_age_secs "$LOCK_DIR")" -lt 30 ]; then
      _wait=0
      while [ ! -f "$LOCK_DIR/owner.json" ] && [ "$_wait" -lt 20 ]; do
        sleep 0.1; _wait=$((_wait + 1))
      done
    fi
    _observed_valid=0
    if read_lock_owner "$LOCK_DIR"; then
      _observed_valid=1
      _opid="$OWNER_PID"; _ostart="$OWNER_START"; _oexe="$OWNER_EXE"
      _oop="$OWNER_OP"; _otoken="$OWNER_TOKEN"
      _proc_exe="$(readlink "/proc/$_opid/exe" 2>/dev/null)"
      _proc_exe="${_proc_exe% (deleted)}"
      if pid_alive "$_opid" && [ "$(proc_start_time "$_opid")" = "$_ostart" ] \
         && [ -n "$_proc_exe" ] && [ "$(canonical "$_proc_exe")" = "$(canonical "$_oexe")" ]; then
        fail "operasi lain sedang berjalan (pid $_opid, op $_oop). Tunggu selesai, lalu coba lagi."
      fi
      # Stale: pid mati, atau start/exe tidak cocok (PID reuse).
    elif [ "$(lock_age_secs "$LOCK_DIR")" -lt 30 ]; then
      fail "lock operasi ada tapi owner tidak terbaca di $LOCK_DIR. Tunggu operasi lain selesai, lalu coba lagi."
    fi
    # Rebut via rename unik supaya dua perebut tidak saling menimpa, lalu
    # verifikasi owner yang benar-benar dipindah token+pid+start_time-nya
    # persis yang diamati. Bila ternyata lock segar proses lain, kembalikan
    # utuh dan nilai ulang; jangan pernah menghapus lock segar.
    _stale="$DATA_DIR/.operation.lock.stale.$$.${LOCK_TOKEN}.$_tries"
    if mv "$LOCK_DIR" "$_stale" 2>/dev/null; then
      _moved_valid=0
      if read_lock_owner "$_stale"; then _moved_valid=1; fi
      _same=0
      if [ "$_observed_valid" = 1 ] && [ "$_moved_valid" = 1 ] \
         && [ "$OWNER_TOKEN" = "$_otoken" ] && [ "$OWNER_PID" = "$_opid" ] \
         && [ "$OWNER_START" = "$_ostart" ]; then
        _same=1
      elif [ "$_observed_valid" = 0 ] && [ "$_moved_valid" = 0 ]; then
        _same=1
      fi
      if [ "$_same" != 1 ]; then
        restore_lock_dir "$_stale" \
          || fail "lock operasi berganti pemilik saat direbut dan gagal dikembalikan; lock segar ada di $_stale, tidak dihapus."
        continue
      fi
      if [ -L "$_stale" ]; then
        rm -f "$_stale" 2>/dev/null
      else
        rm -rf "$_stale" 2>/dev/null
      fi
      fsync_path "$DATA_DIR" 2>/dev/null || true
      continue
    fi
    # Perebut lain menang rename; nilai ulang keadaan lock.
    continue
  done
  fail "tidak bisa mengambil lock operasi di $DATA_DIR sesudah beberapa percobaan."
}

acquire_lock

# ---------- semver ----------
# Exact X.Y.Z saja, sama parse_semver_exact Rust: prerelease/build
# (0.9.0-rc.1, 0.9.0+build) dan leading zero ditolak di semua sumber versi.
valid_semver() {
  printf '%s' "$1" | grep -E '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$' >/dev/null
}
# semver_cmp A B -> -1/0/1 (A<B, sama, A>B). Hanya exact X.Y.Z.
semver_cmp() {
  _ai=1
  while [ "$_ai" -le 3 ]; do
    _av="$(printf '%s' "$1" | cut -d. -f"$_ai")"
    _bv="$(printf '%s' "$2" | cut -d. -f"$_ai")"
    if [ "$_av" -lt "$_bv" ]; then echo -1; return; fi
    if [ "$_av" -gt "$_bv" ]; then echo 1; return; fi
    _ai=$((_ai + 1))
  done
  echo 0
}
# max_semver A B -> yang lebih besar; kosong = tidak ada.
max_semver() {
  if [ -z "$1" ]; then printf '%s' "$2"; return; fi
  if [ -z "$2" ]; then printf '%s' "$1"; return; fi
  if [ "$(semver_cmp "$1" "$2")" = "-1" ]; then printf '%s' "$2";
  else printf '%s' "$1"; fi
}

# ---------- unduhan terbatas ----------
fetch() {
  # fetch URL OUT MAXBYTES MAXTIME ; tmp tujuan harus file biasa bukan symlink.
  # Batas ukuran ditegakkan SELAMA unduh: curl --max-filesize; wget tidak
  # punya batas per-file yang andal, jadi stdout-nya dipipeline ke
  # head -c MAX+1 dengan pipefail dan timeout total. File oversize tidak
  # pernah tertulis penuh ke disk; trio loop yang mengulang unduhan.
  _url="$1"; _out="$2"; _max="$3"; _maxtime="$4"
  [ -f "$_out" ] && [ ! -L "$_out" ] || return 1
  if [ "$DOWNLOADER" = "curl" ]; then
    if [ -t 1 ] && [ "$_max" -gt 1048576 ]; then
      curl -fL --progress-bar --connect-timeout 10 --max-time "$_maxtime" \
        --retry 2 --retry-delay 1 --max-filesize "$_max" "$_url" -o "$_out"
    else
      curl -fsSL --connect-timeout 10 --max-time "$_maxtime" \
        --retry 2 --retry-delay 1 --max-filesize "$_max" "$_url" -o "$_out"
    fi
    _rc=$?
  else
    ( set -o pipefail
      timeout "$_maxtime" wget -q --timeout=15 --tries=1 --waitretry=1 \
        -O - "$_url" | head -c $((_max + 1)) > "$_out" )
    _rc=$?
  fi
  [ "$_rc" -eq 0 ] || return "$_rc"
  [ -f "$_out" ] && [ ! -L "$_out" ] || return 1
  _sz="$(file_size "$_out")"
  case "$_sz" in ''|*[!0-9]*) return 1 ;; esac
  [ "$_sz" -gt 0 ] && [ "$_sz" -le "$_max" ]
}

health_version() {
  # Hanya dipanggil sesudah identitas server terverifikasi penuh.
  # Respons dibatasi 4096 byte selama unduh (curl --max-filesize / wget
  # pipeline head -c 4097 + timeout), versi wajib string semver exact.
  _tmp_health="$(mktemp "$DATA_DIR/.health.tmp.XXXXXX" 2>/dev/null)" || return 1
  _ok=0
  if [ "$DOWNLOADER" = "curl" ]; then
    curl -fsS --connect-timeout 2 --max-time 3 --max-filesize 4096 \
      "http://127.0.0.1:$PORT/healthz" -o "$_tmp_health" 2>/dev/null && _ok=1
  else
    ( set -o pipefail
      timeout 3 wget -q --timeout=3 --tries=1 \
        -O - "http://127.0.0.1:$PORT/healthz" \
        | head -c 4097 > "$_tmp_health" ) 2>/dev/null && _ok=1
  fi
  if [ "$_ok" = 1 ] && [ -f "$_tmp_health" ] && [ ! -L "$_tmp_health" ]; then
    _sz="$(file_size "$_tmp_health")"
    if [ -n "$_sz" ] && [ "$_sz" -le 4096 ] \
       && grep -Eq '"ok"[[:space:]]*:[[:space:]]*true' "$_tmp_health"; then
      _v="$(json_get_typed "$_tmp_health" version string)"
      rm -f "$_tmp_health"
      if valid_semver "$_v"; then printf '%s' "$_v"; return 0; fi
      return 1
    fi
  fi
  rm -f "$_tmp_health"
  return 1
}

# Binary unduhan wajib ELF64 little-endian aarch64 (e_machine 183 di
# offset 18) sebelum replace; hash cocok saja tidak cukup.
verify_elf_aarch64() {
  _sz="$(file_size "$1")"
  case "$_sz" in ''|*[!0-9]*) return 1 ;; esac
  [ "$_sz" -ge 64 ] || return 1
  _bytes="$(od -An -v -tu1 -N 64 "$1" 2>/dev/null | tr '\n' ' ')"
  # shellcheck disable=SC2086 # pemecahan byte memang disengaja
  set -- $_bytes
  [ "$#" -ge 20 ] || return 1
  [ "$1" = "127" ] && [ "$2" = "69" ] && [ "$3" = "76" ] && [ "$4" = "70" ] \
    && [ "$5" = "2" ] && [ "$6" = "1" ] \
    && [ "${19}" = "183" ] && [ "${20}" = "0" ]
}

# ---------- deteksi server dari pidfile ----------
listener_inodes() {
  # Semua listener TCP PORT yang bisa menerima koneksi lokal: 127.0.0.1,
  # 0.0.0.0, ::1, [::], dan v4-mapped ::ffff:127.0.0.1 / ::ffff:0.0.0.0.
  _port_hex="$(printf '%04X' "$PORT")"
  for _f in /proc/net/tcp /proc/net/tcp6; do
    [ -r "$_f" ] || continue
    awk -v port="$_port_hex" '
      NR > 1 && $4 == "0A" {
        split($2, a, ":")
        if (a[2] == port && (a[1] == "0100007F" \
            || a[1] == "00000000" \
            || a[1] == "00000000000000000000000001000000" \
            || a[1] == "00000000000000000000000000000000" \
            || a[1] == "0000000000000000FFFF00000100007F" \
            || a[1] == "0000000000000000FFFF000000000000")) print $10
      }' "$_f" 2>/dev/null
  done
}
pid_owns_listener() {
  # SEMUA listener port harus dimiliki fd pid ini, minimal satu ada.
  # Satu listener asing di alamat lain (mis. ::1) membatalkan identitas.
  _inodes="$(listener_inodes)"
  [ -n "$_inodes" ] || return 1
  _owned=""
  for _fd in "/proc/$1/fd/"*; do
    _link="$(readlink "$_fd" 2>/dev/null)" || continue
    case "$_link" in
      socket:\[*\])
        _ino="${_link#socket:\[}"; _ino="${_ino%\]}"
        _owned="$_owned $_ino"
        ;;
    esac
  done
  for _want in $_inodes; do
    case " $_owned " in
      *" $_want "*) ;;
      *) return 1 ;;
    esac
  done
  return 0
}

SERVER_PID=""; SERVER_START=""; SERVER_PIDFILE_VERSION=""
SERVER_EXE=""; SERVER_ARGV0=""; SERVER_ARGV1=""; SERVER_ARGC=0
SERVER_FORMAT=""; SERVER_PORT_FIELD=""; SERVER_DATA_FIELD=""
PIDFILE_CONTENT=""; SERVER_REASON=""

# verify_server: 0 = server terverifikasi jalan; 1 = tidak ada server
# (pidfile basi tanpa listener; SERVER_PIDFILE_VERSION tetap terisi untuk
# lantai downgrade); 2 = pidfile/listener ada tapi identitas tidak cocok
# (SERVER_REASON). Snapshot identitas disimpan di SERVER_* untuk
# revalidasi sesaat sebelum kill.
verify_server() {
  SERVER_PID=""; SERVER_START=""; SERVER_PIDFILE_VERSION=""; SERVER_REASON=""
  SERVER_EXE=""; SERVER_ARGV0=""; SERVER_ARGV1=""; SERVER_ARGC=0
  SERVER_FORMAT=""; SERVER_PORT_FIELD=""; SERVER_DATA_FIELD=""
  PIDFILE_CONTENT=""
  _pidfile="$DATA_DIR/server.pid"
  _inodes="$(listener_inodes)"
  if [ ! -e "$_pidfile" ] && [ ! -L "$_pidfile" ]; then
    if [ -n "$_inodes" ]; then
      SERVER_REASON="port $PORT dipakai listener asing tanpa pidfile cocok; tidak ada proses dibunuh. Stop aplikasi itu atau pakai PORT lain."
      return 2
    fi
    return 1
  fi
  if [ -L "$_pidfile" ] || [ ! -f "$_pidfile" ]; then
    SERVER_REASON="pidfile $_pidfile bukan file biasa; tidak ada proses dibunuh. Periksa manual."
    return 2
  fi
  _sz="$(file_size "$_pidfile")"
  if [ -z "$_sz" ] || [ "$_sz" -gt 4096 ]; then
    SERVER_REASON="pidfile $_pidfile tidak valid (ukuran); tidak ada proses dibunuh."
    return 2
  fi
  PIDFILE_CONTENT="$(cat "$_pidfile" 2>/dev/null)"
  _trim="$(printf '%s' "$PIDFILE_CONTENT" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
  _format="old"; _pid=""; _pport=""; _pdata=""; _pexe=""; _pstart=""; _pver=""
  case "$_trim" in
    \{*)
      _format="new"
      eval "$(json_assignments "$_pidfile" \
        _pid=pid:number _pport=port:number _pdata=data_dir:string \
        _pexe=exe:string _pstart=start_time:string _pver=version:string)"
      ;;
    *)
      # Format lama persis "pid port", desimal tanpa leading zero.
      _nfields="$(printf '%s' "$_trim" | awk '{print NF}')"
      if [ "$_nfields" != "2" ]; then
        SERVER_REASON="pidfile $_pidfile format tidak dikenal; tidak ada proses dibunuh. Stop server manual (Ctrl+C), lalu install lagi."
        return 2
      fi
      _pid="$(printf '%s' "$_trim" | awk '{print $1}')"
      _pport="$(printf '%s' "$_trim" | awk '{print $2}')"
      ;;
  esac
  SERVER_FORMAT="$_format"
  case "$_pid" in ''|*[!0-9]*|0|0*)
    SERVER_REASON="pidfile $_pidfile pid tidak valid; tidak ada proses dibunuh."
    return 2 ;;
  esac
  if [ "$_pid" = "$$" ]; then
    SERVER_REASON="pidfile menunjuk installer sendiri; tidak ada proses dibunuh."
    return 2
  fi
  case "$_pport" in ''|*[!0-9]*|0|0*)
    SERVER_REASON="pidfile $_pidfile port tidak valid; tidak ada proses dibunuh."
    return 2 ;;
  esac
  SERVER_PORT_FIELD="$_pport"
  if [ "$_pport" != "$PORT" ]; then
    SERVER_REASON="pidfile port $_pport tidak sama PORT $PORT; server tidak dibunuh. Samakan PORT dengan server yang jalan, lalu install lagi."
    return 2
  fi
  if [ "$_format" = "new" ]; then
    case "$_pstart" in ''|*[!0-9]*)
      SERVER_REASON="pidfile start_time tidak valid (wajib string digit); tidak ada proses dibunuh."
      return 2 ;;
    esac
    if [ -z "$_pdata" ] || [ "$(canonical "$_pdata")" != "$DATA_DIR" ]; then
      SERVER_REASON="pidfile data_dir tidak sama DATA_DIR $DATA_DIR; server tidak dibunuh. Samakan DATA_DIR dengan server yang jalan, lalu install lagi."
      return 2
    fi
    SERVER_DATA_FIELD="$(canonical "$_pdata")"
    case "$_pexe" in /*) ;; *)
      SERVER_REASON="pidfile exe tidak valid; tidak ada proses dibunuh."
      return 2 ;;
    esac
    if ! valid_semver "$_pver"; then
      SERVER_REASON="pidfile version tidak valid (wajib semver exact X.Y.Z); tidak ada proses dibunuh."
      return 2
    fi
    SERVER_PIDFILE_VERSION="$_pver"
  fi
  if ! pid_alive "$_pid"; then
    # Pidfile basi. Bila port tetap dipakai, itu listener asing.
    if [ -n "$_inodes" ]; then
      SERVER_REASON="port $PORT dipakai proses lain dan pidfile basi; tidak ada proses dibunuh. Stop aplikasi itu atau pakai PORT lain."
      return 2
    fi
    return 1
  fi
  _start="$(proc_start_time "$_pid")"
  if [ "$_format" = "new" ] && [ "$_pstart" != "$_start" ]; then
    SERVER_REASON="pidfile start_time tidak cocok (PID kemungkinan dipakai ulang proses lain); tidak ada proses dibunuh."
    return 2
  fi
  _exe="$(readlink "/proc/$_pid/exe" 2>/dev/null)"
  _exe="${_exe% (deleted)}"
  if [ -z "$_exe" ]; then
    SERVER_REASON="exe proses pid $_pid tidak terbaca; tidak ada proses dibunuh."
    return 2
  fi
  _exe_canon="$(canonical "$_exe")"
  if [ "$_format" = "new" ]; then
    _want_exe="$(canonical "$_pexe")"
    if [ "$_exe_canon" != "$_want_exe" ]; then
      SERVER_REASON="exe proses pid $_pid tidak cocok pidfile; tidak ada proses dibunuh."
      return 2
    fi
  else
    _want_exe="$_exe_canon"
  fi
  _base="${_exe##*/}"
  if [ "$_base" != "nekorouter" ] && [ "$_base" != "9router-termux" ] && [ "$_base" != "router9-termux" ]; then
    SERVER_REASON="exe proses pid $_pid bukan binary NekoRouter; tidak ada proses dibunuh."
    return 2
  fi
  if [ "$_want_exe" != "$BIN_CANON" ]; then
    # Server jalan dari folder lain: installer hanya mengupdate binary di
    # folder install ini. Tolak, jangan bunuh lalu ganti folder lain.
    SERVER_REASON="server jalan dari exe di luar folder install ($_want_exe), bukan $BIN_CANON; server tidak dibunuh dan folder lain tidak diubah. Stop server itu manual (Ctrl+C di sesinya, atau perintah stop dari binary asalnya), lalu ulangi install ini."
    return 2
  fi
  # argv persis dari cmdline NUL: argv0 resolve ke exe yang sama,
  # sisanya kosong atau tepat "serve".
  _argv=()
  if command -v mapfile >/dev/null 2>&1; then
    mapfile -d '' -t _argv < "/proc/$_pid/cmdline" 2>/dev/null
  else
    while IFS= read -r -d '' _arg; do _argv+=("$_arg"); done < "/proc/$_pid/cmdline"
  fi
  if [ "${#_argv[@]}" -lt 1 ] || [ "${#_argv[@]}" -gt 2 ]; then
    SERVER_REASON="argv proses pid $_pid bukan server (tanpa argumen/serve); tidak ada proses dibunuh."
    return 2
  fi
  if [ "${#_argv[@]}" -eq 2 ] && [ "${_argv[1]}" != "serve" ]; then
    SERVER_REASON="argv proses pid $_pid bukan server (tanpa argumen/serve); tidak ada proses dibunuh."
    return 2
  fi
  _argv0="${_argv[0]}"
  case "$_argv0" in
    */*)
      case "$_argv0" in
        /*) _argv0_path="$_argv0" ;;
        *) _cwd="$(readlink "/proc/$_pid/cwd" 2>/dev/null)"
           _argv0_path="$_cwd/$_argv0" ;;
      esac
      if [ "$(canonical "$_argv0_path")" != "$_want_exe" ]; then
        SERVER_REASON="argv0 proses pid $_pid tidak menunjuk exe pidfile; tidak ada proses dibunuh."
        return 2
      fi
      ;;
    *)
      if [ "$_argv0" != "$_base" ]; then
        SERVER_REASON="argv0 proses pid $_pid tidak cocok exe; tidak ada proses dibunuh."
        return 2
      fi
      ;;
  esac
  if ! pid_owns_listener "$_pid"; then
    if [ -n "$_inodes" ]; then
      SERVER_REASON="socket port $PORT tidak semuanya milik pid $_pid (listener asing di alamat lain); tidak ada proses dibunuh."
    else
      SERVER_REASON="server pid $_pid terverifikasi tapi belum listen di port $PORT; tidak dibunuh. Tunggu siap atau stop manual, lalu install lagi."
    fi
    return 2
  fi
  SERVER_PID="$_pid"
  SERVER_START="$_start"
  SERVER_EXE="$_want_exe"
  SERVER_ARGC="${#_argv[@]}"
  SERVER_ARGV0="$_argv0"
  SERVER_ARGV1="${_argv[1]:-}"
  return 0
}

verify_server
_server_rc=$?
SERVER_RUNNING=0
if [ "$_server_rc" -eq 2 ]; then
  fail "$SERVER_REASON"
elif [ "$_server_rc" -eq 0 ]; then
  SERVER_RUNNING=1
fi
# Snapshot identitas awal; revalidasi sebelum kill wajib persis sama.
EXPECTED_PID="$SERVER_PID"; EXPECTED_START="$SERVER_START"
EXPECTED_EXE="$SERVER_EXE"; EXPECTED_ARGC="$SERVER_ARGC"
EXPECTED_ARGV0="$SERVER_ARGV0"; EXPECTED_ARGV1="$SERVER_ARGV1"
EXPECTED_FORMAT="$SERVER_FORMAT"; EXPECTED_PORT_FIELD="$SERVER_PORT_FIELD"
EXPECTED_DATA_FIELD="$SERVER_DATA_FIELD"
EXPECTED_PIDFILE_VERSION="$SERVER_PIDFILE_VERSION"
EXPECTED_PIDFILE_CONTENT="$PIDFILE_CONTENT"

# ---------- versi lama / lantai anti-downgrade ----------
read_verfile() {
  # Sets VERFILE_VERSION + HAD_VERFILE; fail-closed bila invalid.
  VERFILE_VERSION=""; HAD_VERFILE=0
  if [ -L "$VERFILE" ]; then
    fail "$VERFILE adalah symlink, tolak. Periksa manual."
  fi
  if [ -e "$VERFILE" ]; then
    [ -f "$VERFILE" ] || fail "$VERFILE bukan file biasa. Periksa manual."
    HAD_VERFILE=1
    _vsz="$(file_size "$VERFILE")"
    if [ -z "$_vsz" ] || [ "$_vsz" -gt 128 ]; then
      fail "file VERSION di samping binary tidak valid; install ditolak supaya tidak downgrade diam-diam."
    fi
    VERFILE_VERSION="$(tr -d '[:space:]' < "$VERFILE")"
    if ! valid_semver "$VERFILE_VERSION"; then
      fail "file VERSION di samping binary tidak valid (wajib semver exact X.Y.Z); install ditolak supaya tidak downgrade diam-diam."
    fi
  fi
}
OLD_VERSION=""; BACKUP_VERSION=""; HEALTH_VERSION=""
if [ -L "$BIN" ]; then
  fail "$BIN adalah symlink, tolak menimpa. Pindahkan symlink itu dulu."
fi
if [ -e "$BIN" ] && [ ! -f "$BIN" ]; then
  fail "$BIN bukan file biasa, tolak menimpa. Periksa manual."
fi
[ -f "$BIN" ] && HAD_BIN=1
read_verfile
EXPECTED_HAD_BIN="$HAD_BIN"; EXPECTED_HAD_VERFILE="$HAD_VERFILE"
EXPECTED_VERFILE_VERSION="$VERFILE_VERSION"
# Snapshot hash binary disk: .bak adalah salinan file ini, jadi versi
# backup dan isi backup wajib terikat hash ini (diverifikasi ulang pada
# salinan backup dan sesaat sebelum replace). Tidak terbaca = fail-closed
# sebelum unduhan/stop; backup-nya toh akan gagal disalin.
DISK_BIN_SHA=""
if [ "$HAD_BIN" = 1 ]; then
  if ! DISK_BIN_SHA="$(sha256_of "$BIN")"; then
    fail "binary lama di disk $BIN tidak bisa dibaca/di-hash; server tidak dibunuh dan install ditolak supaya versi backup tidak ditebak. Periksa izin file, lalu install lagi."
  fi
fi
# Lantai = maksimum semua sumber yang ada. Ketidaksepakatan antar sumber
# tidak ditoleransi dengan memilih yang rendah: yang tertinggi menang.
# BACKUP_VERSION terpisah dari lantai: ia versi isi binary disk (.bak).
# File VERSION di samping binary adalah otoritas versi disk, jadi health
# proses yang lebih lama/baru tidak pernah menimpanya (disk 0.9.0 dengan
# proses 0.8.0 yang masih jalan => VERSION.bak 0.9.0, lantai tetap 0.9.0).
OLD_VERSION="$VERFILE_VERSION"
BACKUP_VERSION="$VERFILE_VERSION"
if [ "$SERVER_RUNNING" = 1 ]; then
  # Server jalan tapi health tidak terbaca = fail-closed, walau pidfile
  # dan VERSION sepakat: versi sebenarnya tidak bisa dipastikan.
  if ! HEALTH_VERSION="$(health_version)"; then
    fail "server lama terverifikasi jalan tapi health tidak terbaca; server tidak dibunuh dan install ditolak supaya tidak downgrade diam-diam. Stop manual (Ctrl+C), lalu install lagi."
  fi
  OLD_VERSION="$(max_semver "$OLD_VERSION" "$SERVER_PIDFILE_VERSION")"
  OLD_VERSION="$(max_semver "$OLD_VERSION" "$HEALTH_VERSION")"
  if [ -z "$VERFILE_VERSION" ] && [ "$HAD_BIN" = 1 ]; then
    # Tanpa VERSION, health hanya membuktikan versi PROSES. Ia baru boleh
    # jadi versi backup bila isi binary disk terbukti persis exe proses
    # berjalan; beda/tidak terbukti = versi disk tidak diketahui dan
    # target bisa saja downgrade disk diam-diam, jadi tolak sebelum stop.
    _proc_sha="$(sha256_of "/proc/$SERVER_PID/exe")" || _proc_sha=""
    if [ -z "$_proc_sha" ] || [ "$_proc_sha" != "$DISK_BIN_SHA" ]; then
      fail "binary di disk berbeda dari proses server yang jalan dan file VERSION tidak ada; versi isi backup (.bak) tidak bisa dibuktikan sama dengan health v$HEALTH_VERSION, jadi install ditolak sebelum stop supaya tidak downgrade binary disk diam-diam dan server tidak dibunuh." \
        "Stop server manual (Ctrl+C), tulis versi binary di disk yang benar ke $VERFILE (semver exact X.Y.Z), lalu ulangi install; atau pulihkan binary disk ke versi proses yang jalan, lalu ulangi install."
    fi
    BACKUP_VERSION="$HEALTH_VERSION"
  fi
elif [ -n "$SERVER_PIDFILE_VERSION" ] \
     && { [ "$HAD_BIN" = 0 ] || [ -n "$VERFILE_VERSION" ]; }; then
  # Pidfile basi hanya menaikkan lantai; ia tidak sendirian membuktikan
  # versi binary lama yang masih ada di disk tanpa file VERSION.
  OLD_VERSION="$(max_semver "$OLD_VERSION" "$SERVER_PIDFILE_VERSION")"
fi
if [ -z "$OLD_VERSION" ] && [ "$HAD_BIN" = 1 ]; then
  fail "binary lama ada tapi versinya tidak diketahui dan server tidak jalan; install ditolak supaya tidak downgrade." \
    "Jalankan dulu server lama di sesi lain: cd ~/nekorouter && ./nekorouter  lalu ulangi one-liner ini; installer membaca versi dari health terverifikasi dan menghentikannya dengan aman."
fi
if [ "$HAD_BIN" = 1 ] && [ -z "$BACKUP_VERSION" ]; then
  BACKUP_VERSION="$OLD_VERSION"
fi

# ---------- unduh trio VERSION+SHA256SUMS+binary ----------
make_tmp() {
  _t="$(mktemp "$DIR/$1.XXXXXX" 2>/dev/null)" || return 1
  if [ -L "$_t" ] || [ ! -f "$_t" ]; then rm -f "$_t"; return 1; fi
  chmod 600 "$_t" 2>/dev/null || true
  printf '%s' "$_t"
}
TMP_BIN="$(make_tmp .nekorouter.tmp)" || fail "tidak bisa membuat file sementara unik di $DIR"
TMP_SUMS="$(make_tmp .SHA256SUMS.tmp)" || fail "tidak bisa membuat file sementara unik di $DIR"
TMP_VER="$(make_tmp .VERSION.tmp)" || fail "tidak bisa membuat file sementara unik di $DIR"

sum_for() {
  # Tepat satu entri untuk nama persis; cetak hash lowercase.
  awk -v name="$2" '
    {
      hash = $1; file = $2
      sub(/^\*/, "", file); sub(/^\.\//, "", file)
      if (file == name) { count++; found = hash }
    }
    END { if (count == 1) print tolower(found) }' "$1"
}

printf '%sMengunduh NekoRouter...%s\n' "$C_AMBER" "$C_OFF"
TARGET_VERSION=""
_attempt=1
while [ "$_attempt" -le 3 ]; do
  _bust="?v=$(date +%s)-$_attempt-$$"
  _ok=1
  fetch "$BASE/SHA256SUMS.txt$_bust" "$TMP_SUMS" 4096 30 || _ok=0
  if [ "$_ok" = 1 ]; then
    _sha_bin="$(sum_for "$TMP_SUMS" nekorouter-arm64)"
    _sha_ver="$(sum_for "$TMP_SUMS" VERSION)"
    case "$_sha_bin" in *[!0-9a-f]*|'') _ok=0 ;; esac
    case "$_sha_ver" in *[!0-9a-f]*|'') _ok=0 ;; esac
    [ "${#_sha_bin}" -eq 64 ] && [ "${#_sha_ver}" -eq 64 ] || _ok=0
  fi
  if [ "$_ok" = 1 ]; then
    fetch "$BASE/VERSION$_bust" "$TMP_VER" 128 30 || _ok=0
  fi
  if [ "$_ok" = 1 ]; then
    _actual_ver="$(sha256_of "$TMP_VER")" || _actual_ver=""
    [ "$_actual_ver" = "$_sha_ver" ] || _ok=0
  fi
  if [ "$_ok" = 1 ]; then
    TARGET_VERSION="$(tr -d '[:space:]' < "$TMP_VER")"
    valid_semver "$TARGET_VERSION" || _ok=0
  fi
  if [ "$_ok" = 1 ]; then
    fetch "$BASE/nekorouter-arm64$_bust" "$TMP_BIN" 67108864 300 || _ok=0
  fi
  if [ "$_ok" = 1 ]; then
    _actual_bin="$(sha256_of "$TMP_BIN")" || _actual_bin=""
    [ "$_actual_bin" = "$_sha_bin" ] || _ok=0
  fi
  [ "$_ok" = 1 ] && break
  if [ "$_attempt" -eq 3 ]; then
    fail "unduhan trio VERSION+SHA256SUMS+binary gagal atau belum sinkron sesudah 3 percobaan; binary lama tidak diubah. Cek koneksi, tunggu semenit, coba lagi."
  fi
  printf '%sBelum sinkron, mengunduh ulang trio VERSION+hash+binary...%s\n' "$C_DIM" "$C_OFF"
  _attempt=$((_attempt + 1))
  sleep 1
done

if ! verify_elf_aarch64 "$TMP_BIN"; then
  fail "binary unduhan bukan ELF64 aarch64 (e_machine 183); install ditolak sebelum stop/replace, binary lama tidak diubah."
fi
if [ -n "$OLD_VERSION" ]; then
  printf 'Versi lama: v%s -> target: v%s\n' "$OLD_VERSION" "$TARGET_VERSION"
  if [ "$(semver_cmp "$TARGET_VERSION" "$OLD_VERSION")" = "-1" ]; then
    fail "target v$TARGET_VERSION lebih lama dari lantai versi v$OLD_VERSION (maksimum pidfile/VERSION/health); downgrade ditolak, tidak ada yang diubah."
  fi
else
  printf 'Belum terpasang -> target: v%s\n' "$TARGET_VERSION"
fi
printf '%sOK%s binary v%s terverifikasi SHA256 + ELF aarch64.\n' "$C_OK" "$C_OFF" "$TARGET_VERSION"
# Binary disk sudah persis target (hash sama): install ulang tidak
# boleh menimpa .bak lama dengan salinan versi yang sama, itu
# menghancurkan rollback ke versi sebelumnya. Tidak ada binary
# diganti, server tidak dihentikan, backup tidak disentuh. Hash disk
# dicek ulang sekarang (bukan snapshot awal) sebelum keputusan ini.
if [ "$HAD_BIN" = 1 ] && [ "$DISK_BIN_SHA" = "$_sha_bin" ]; then
  _disk_sha_now="$(sha256_of "$BIN")" || _disk_sha_now=""
  if [ "$_disk_sha_now" = "$_sha_bin" ]; then
    if [ "$VERFILE_VERSION" != "$TARGET_VERSION" ]; then
      TMP_VERFILE="$(make_tmp .VERSION.new)" || fail "tidak bisa membuat file VERSION sementara."
      printf '%s\n' "$TARGET_VERSION" > "$TMP_VERFILE" || fail "tidak bisa menulis VERSION baru."
      chmod 644 "$TMP_VERFILE" 2>/dev/null || true
      fsync_path "$TMP_VERFILE" || fail "VERSION baru gagal di-fsync; tidak ada yang diubah."
      mv "$TMP_VERFILE" "$VERFILE" || fail "memasang VERSION gagal; binary dan backup tidak diubah."
      TMP_VERFILE=""
      fsync_path "$DIR" || true
    fi
    printf '%sOK%s sudah versi terbaru v%s di %s (hash exe cocok).\n' \
      "$C_OK" "$C_OFF" "$TARGET_VERSION" "$BIN"
    printf 'Tidak ada binary diganti dan backup rollback lama tidak disentuh.\n'
    if [ "$SERVER_RUNNING" = 1 ] && [ "$HEALTH_VERSION" != "$TARGET_VERSION" ]; then
      printf 'Server yang jalan masih v%s; restart untuk memakai v%s:\n' \
        "$HEALTH_VERSION" "$TARGET_VERSION"
      printf '  cd ~/nekorouter && ./nekorouter restart\n'
    elif [ "$SERVER_RUNNING" = 1 ]; then
      printf 'Server v%s sudah jalan; tidak perlu restart.\n' "$TARGET_VERSION"
    else
      printf 'Jalankan:\n  cd ~/nekorouter && termux-wake-lock && ./nekorouter\n'
    fi
    printf 'Rollback manual bila perlu: ./nekorouter rollback\n'
    exit 0
  fi
fi
# Tujuan backup persisten harus file biasa / belum ada; symlink/direktori
# ditolak sebelum stop supaya rollback tidak menimpa target symlink.
if [ "$HAD_BIN" = 1 ]; then
  for _bak in "$BIN.bak" "$VERFILE.bak"; do
    if [ -L "$_bak" ] || { [ -e "$_bak" ] && [ ! -f "$_bak" ]; }; then
      fail "$_bak bukan file biasa; install ditolak sebelum stop supaya backup rollback aman. Pindahkan dulu."
    fi
  done
fi

# ---------- backup sebelum stop/replace ----------
if [ "$HAD_BIN" = 1 ]; then
  BACKUP_BIN="$(make_tmp .nekorouter.backup)" || fail "tidak bisa membuat backup binary lama."
  if ! cp "$BIN" "$BACKUP_BIN" || [ -L "$BACKUP_BIN" ]; then
    fail "backup binary lama gagal; server dan binary lama tidak diubah."
  fi
  # Isi salinan wajib persis binary disk yang versinya sudah ditentukan;
  # disk yang berganti di tengah unduhan tidak boleh jadi .bak berlabel
  # versi lama. Gagal di sini = sebelum stop, server tetap jalan.
  _backup_sha="$(sha256_of "$BACKUP_BIN")" || _backup_sha=""
  if [ "$_backup_sha" != "$DISK_BIN_SHA" ]; then
    fail "isi backup binary lama tidak sama dengan binary disk yang diverifikasi (binary disk berubah sesudah unduhan?); server tidak dibunuh dan binary lama tidak ditimpa. Ulangi install untuk verifikasi segar."
  fi
  chmod 755 "$BACKUP_BIN" 2>/dev/null || true
  fsync_path "$BACKUP_BIN" || fail "backup binary lama gagal di-fsync; tidak ada yang diubah."
fi
if [ "$HAD_VERFILE" = 1 ]; then
  BACKUP_VER="$(make_tmp .VERSION.backup)" || fail "tidak bisa membuat backup VERSION lama."
  if ! cp "$VERFILE" "$BACKUP_VER" || [ -L "$BACKUP_VER" ]; then
    fail "backup VERSION lama gagal; server dan binary lama tidak diubah."
  fi
  chmod 644 "$BACKUP_VER" 2>/dev/null || true
  fsync_path "$BACKUP_VER" || fail "backup VERSION lama gagal di-fsync; tidak ada yang diubah."
fi
if [ "$HAD_BIN" = 1 ]; then
  TMP_VERBAK="$(make_tmp .VERSION.bak.new)" || fail "tidak bisa membuat VERSION.bak sementara."
  printf '%s\n' "$BACKUP_VERSION" > "$TMP_VERBAK" || fail "tidak bisa menulis VERSION.bak sementara."
  chmod 644 "$TMP_VERBAK" 2>/dev/null || true
  fsync_path "$TMP_VERBAK" || fail "VERSION.bak sementara gagal di-fsync; tidak ada yang diubah."
fi
TMP_VERFILE="$(make_tmp .VERSION.new)" || fail "tidak bisa membuat file VERSION sementara."
printf '%s\n' "$TARGET_VERSION" > "$TMP_VERFILE" || fail "tidak bisa menulis VERSION baru."
chmod 644 "$TMP_VERFILE" 2>/dev/null || true
fsync_path "$TMP_VERFILE" || fail "VERSION baru gagal di-fsync; tidak ada yang diubah."
chmod 755 "$TMP_BIN" || fail "tidak bisa membuat binary baru executable."
fsync_path "$TMP_BIN" || fail "binary baru gagal di-fsync; tidak ada yang diubah."
fsync_path "$DIR" || true

restore_backup() {
  # Pulihkan binary+VERSION lama sesudah kegagalan replace.
  _restored=1
  if [ "$HAD_BIN" = 1 ] && [ -n "$BACKUP_BIN" ] && [ -f "$BACKUP_BIN" ]; then
    if ! mv "$BACKUP_BIN" "$BIN" 2>/dev/null; then
      cp "$BACKUP_BIN" "$BIN" 2>/dev/null || _restored=0
    fi
    chmod 755 "$BIN" 2>/dev/null || true
  elif [ "$HAD_BIN" = 0 ]; then
    rm -f "$BIN" 2>/dev/null
  fi
  if [ "$HAD_VERFILE" = 1 ] && [ -n "$BACKUP_VER" ] && [ -f "$BACKUP_VER" ]; then
    mv "$BACKUP_VER" "$VERFILE" 2>/dev/null \
      || cp "$BACKUP_VER" "$VERFILE" 2>/dev/null || _restored=0
  elif [ "$HAD_VERFILE" = 0 ]; then
    rm -f "$VERFILE" 2>/dev/null
  fi
  fsync_path "$DIR" 2>/dev/null || true
  if [ "$_restored" != 1 ]; then KEEP_BACKUP=1; fi
  [ "$_restored" = 1 ]
}

# Revalidasi identitas penuh sesaat sebelum kill/replace, sesudah unduhan
# dan backup. Apa pun berubah (PID reuse, server baru, exe/argv/socket/
# port/data/health/VERSION berubah, listener baru muncul) = gagal tanpa
# membunuh; ulangi install dari awal untuk verifikasi segar.
revalidate_before_replace() {
  verify_server
  _rc=$?
  if [ "$SERVER_RUNNING" = 1 ]; then
    if [ "$_rc" -ne 0 ] \
       || [ "$SERVER_PID" != "$EXPECTED_PID" ] \
       || [ "$SERVER_START" != "$EXPECTED_START" ] \
       || [ "$SERVER_EXE" != "$EXPECTED_EXE" ] \
       || [ "$SERVER_ARGC" != "$EXPECTED_ARGC" ] \
       || [ "$SERVER_ARGV0" != "$EXPECTED_ARGV0" ] \
       || [ "$SERVER_ARGV1" != "$EXPECTED_ARGV1" ] \
       || [ "$SERVER_FORMAT" != "$EXPECTED_FORMAT" ] \
       || [ "$SERVER_PORT_FIELD" != "$EXPECTED_PORT_FIELD" ] \
       || [ "$SERVER_DATA_FIELD" != "$EXPECTED_DATA_FIELD" ] \
       || [ "$SERVER_PIDFILE_VERSION" != "$EXPECTED_PIDFILE_VERSION" ] \
       || [ "$PIDFILE_CONTENT" != "$EXPECTED_PIDFILE_CONTENT" ]; then
      fail "identitas server berubah sesudah unduhan (PID reuse/server baru/pidfile berubah); tidak ada proses dibunuh dan binary lama tidak ditimpa. Ulangi install untuk verifikasi segar."
    fi
    if ! _hv2="$(health_version)" || [ "$_hv2" != "$HEALTH_VERSION" ]; then
      fail "health server berubah/tidak terbaca sesudah unduhan; tidak ada proses dibunuh dan binary lama tidak ditimpa. Ulangi install untuk verifikasi segar."
    fi
  else
    if [ "$_rc" -ne 1 ] \
       || [ "$PIDFILE_CONTENT" != "$EXPECTED_PIDFILE_CONTENT" ] \
       || [ "$SERVER_PIDFILE_VERSION" != "$EXPECTED_PIDFILE_VERSION" ]; then
      fail "server/listener/pidfile baru muncul sesudah unduhan; tidak ada proses dibunuh dan binary lama tidak ditimpa. Ulangi install untuk verifikasi segar."
    fi
  fi
  read_verfile
  if [ "$HAD_VERFILE" != "$EXPECTED_HAD_VERFILE" ] \
     || [ "$VERFILE_VERSION" != "$EXPECTED_VERFILE_VERSION" ]; then
    fail "file VERSION berubah sesudah unduhan; tidak ada proses dibunuh dan binary lama tidak ditimpa. Ulangi install untuk verifikasi segar."
  fi
  _had_bin_now=0
  [ -f "$BIN" ] && [ ! -L "$BIN" ] && _had_bin_now=1
  if [ "$_had_bin_now" != "$EXPECTED_HAD_BIN" ] \
     || { [ "$EXPECTED_HAD_BIN" = 0 ] && { [ -e "$BIN" ] || [ -L "$BIN" ]; }; }; then
    fail "binary di folder install berubah sesudah unduhan; tidak ada proses dibunuh. Ulangi install untuk verifikasi segar."
  fi
  if [ "$EXPECTED_HAD_BIN" = 1 ]; then
    # Isi disk dan salinan backup wajib tetap yang versinya ditentukan di
    # awal; kalau tidak, VERSION.bak/metadata tidak lagi terikat .bak dan
    # lantai downgrade disk bisa dilewati dengan menukar binary di tengah.
    _disk_sha_now="$(sha256_of "$BIN")" || _disk_sha_now=""
    _backup_sha_now=""
    if [ -n "$BACKUP_BIN" ] && [ -f "$BACKUP_BIN" ] && [ ! -L "$BACKUP_BIN" ]; then
      _backup_sha_now="$(sha256_of "$BACKUP_BIN")" || _backup_sha_now=""
    fi
    if [ "$_disk_sha_now" != "$DISK_BIN_SHA" ] \
       || [ "$_backup_sha_now" != "$DISK_BIN_SHA" ]; then
      fail "binary di disk atau salinan backup berubah sesudah unduhan; tidak ada proses dibunuh dan binary lama tidak ditimpa. Ulangi install untuk verifikasi segar."
    fi
  fi
}
revalidate_before_replace

# ---------- stop server lama terverifikasi ----------
if [ "$SERVER_RUNNING" = 1 ]; then
  printf 'Server lama v%s jalan (PID %s), menghentikannya dengan aman...\n' \
    "$HEALTH_VERSION" "$SERVER_PID"
  kill -TERM "$SERVER_PID" 2>/dev/null || true
  _waited=0
  while [ "$_waited" -lt 100 ]; do
    _gone=0
    if ! pid_alive "$SERVER_PID"; then _gone=1;
    elif [ "$(proc_start_time "$SERVER_PID")" != "$SERVER_START" ]; then _gone=1; fi
    if [ "$_gone" = 1 ] && [ -z "$(listener_inodes)" ]; then break; fi
    sleep 0.1
    _waited=$((_waited + 1))
  done
  _gone=0
  if ! pid_alive "$SERVER_PID"; then _gone=1;
  elif [ "$(proc_start_time "$SERVER_PID")" != "$SERVER_START" ]; then _gone=1; fi
  if [ "$_gone" != 1 ] || [ -n "$(listener_inodes)" ]; then
    fail "server lama tidak berhenti dalam 10 detik; binary lama tidak ditimpa. Stop manual Ctrl+C di sesi server, lalu install lagi."
  fi
  # Bersihkan pidfile basi hanya bila isinya persis yang kita verifikasi.
  if [ "$(cat "$DATA_DIR/server.pid" 2>/dev/null)" = "$PIDFILE_CONTENT" ]; then
    rm -f "$DATA_DIR/server.pid" 2>/dev/null
  fi
fi

# Listener asing yang muncul sesudah stop: jangan replace di atasnya.
if [ -n "$(listener_inodes)" ]; then
  fail "port $PORT sekarang dipakai proses lain; binary lama tidak ditimpa dan tidak ada proses dibunuh."
fi

# ---------- replace atomik binary+VERSION ----------
REPLACING=1
if [ -L "$TMP_BIN" ] || [ ! -f "$TMP_BIN" ]; then
  restore_backup || true
  fail "file binary sementara berubah jadi symlink/bukan file; install dibatalkan."
fi
if ! mv "$TMP_BIN" "$BIN"; then
  if restore_backup; then
    REPLACING=0
    fail "memasang binary baru gagal; binary lama dipulihkan." \
      "Jalankan lagi versi lama: cd ~/nekorouter && termux-wake-lock && ./nekorouter"
  fi
  fail "memasang binary baru gagal dan pemulihan otomatis gagal; backup ada di $BACKUP_BIN" \
    "Pulihkan manual: mv $BACKUP_BIN $BIN lalu jalankan ./nekorouter"
fi
TMP_BIN=""
if ! mv "$TMP_VERFILE" "$VERFILE"; then
  if restore_backup; then
    REPLACING=0
    fail "memasang VERSION baru gagal; binary lama dipulihkan." \
      "Jalankan lagi versi lama: cd ~/nekorouter && termux-wake-lock && ./nekorouter"
  fi
  fail "memasang VERSION baru gagal dan pemulihan otomatis gagal; backup ada di $BACKUP_BIN" \
    "Pulihkan manual: mv $BACKUP_BIN $BIN lalu jalankan ./nekorouter"
fi
TMP_VERFILE=""
fsync_path "$BIN" || true
fsync_path "$VERFILE" || true
fsync_path "$DIR" || true
REPLACING=0
INSTALL_SUCCEEDED=1

# Metadata rollback DATA_DIR/update-backup.json, kontrak sama dengan
# write_backup_metadata Rust: {version,sha256,exe,bak}, version =
# BACKUP_VERSION terikat binary disk, sha256 = isi .bak persis. Tulis
# atomik via tmp unik mktemp di DATA_DIR (anti-symlink, mode 600),
# fsync, lalu rename. Supaya rollback dashboard mengenal .bak legacy
# (mis. 0.6.0) dari hash metadata tanpa probe binary backup.
# Gagal = return 1 saja; pemanggil memperingatkan, install tetap sukses
# dan VERSION.bak tetap ada.
write_update_backup_metadata() {
  _meta="$DATA_DIR/update-backup.json"
  # Tujuan direktori/file khusus ditolak: mv biasa akan memasukkan tmp
  # KE DALAM direktori tujuan. Symlink tujuan boleh: rename menimpanya
  # sendiri, bukan targetnya.
  if [ -e "$_meta" ] && [ ! -f "$_meta" ] && [ ! -L "$_meta" ]; then
    return 1
  fi
  # Path berkarakter kontrol tidak bisa di-escape json_escape sederhana;
  # jangan tulis JSON rusak, biar pemanggil memperingatkan saja. Newline
  # dicek terpisah: grep tidak melihatnya sebagai isi baris.
  case "$BIN" in *$'\n'*|*$'\r'*|*$'\t'*) return 1 ;; esac
  if printf '%s%s' "$BIN" "$BIN.bak" | grep '[[:cntrl:]]' >/dev/null; then
    return 1
  fi
  valid_semver "$BACKUP_VERSION" || return 1
  _bak_sha="$(sha256_of "$BIN.bak")" || return 1
  [ "$_bak_sha" = "$DISK_BIN_SHA" ] || return 1
  TMP_METADATA="$(mktemp "$DATA_DIR/.update-backup.json.tmp.XXXXXX" 2>/dev/null)" \
    || { TMP_METADATA=""; return 1; }
  if [ -L "$TMP_METADATA" ] || [ ! -f "$TMP_METADATA" ]; then
    rm -f "$TMP_METADATA" 2>/dev/null; TMP_METADATA=""; return 1
  fi
  chmod 600 "$TMP_METADATA" 2>/dev/null \
    || { rm -f "$TMP_METADATA" 2>/dev/null; TMP_METADATA=""; return 1; }
  if ! printf '{"version":"%s","sha256":"%s","exe":"%s","bak":"%s"}\n' \
      "$(json_escape "$BACKUP_VERSION")" "$_bak_sha" \
      "$(json_escape "$BIN")" "$(json_escape "$BIN.bak")" \
      > "$TMP_METADATA"; then
    rm -f "$TMP_METADATA" 2>/dev/null; TMP_METADATA=""; return 1
  fi
  chmod 600 "$TMP_METADATA" 2>/dev/null \
    || { rm -f "$TMP_METADATA" 2>/dev/null; TMP_METADATA=""; return 1; }
  fsync_path "$TMP_METADATA" \
    || { rm -f "$TMP_METADATA" 2>/dev/null; TMP_METADATA=""; return 1; }
  if [ -L "$TMP_METADATA" ] || [ ! -f "$TMP_METADATA" ]; then
    rm -f "$TMP_METADATA" 2>/dev/null; TMP_METADATA=""; return 1
  fi
  # mv -T: rename atomik sebagai file biasa; menimpa symlink tujuan itu
  # sendiri (bukan targetnya) dan gagal bila tujuan berubah jadi
  # direktori, bukan memasukkan tmp ke dalamnya.
  if ! mv -T "$TMP_METADATA" "$_meta" 2>/dev/null; then
    rm -f "$TMP_METADATA" 2>/dev/null; TMP_METADATA=""; return 1
  fi
  TMP_METADATA=""
  fsync_path "$DATA_DIR" || true
  return 0
}

# Sukses: backup lama disimpan persisten untuk rollback manual, tidak
# dibuang. Install tidak start, jadi binary baru belum terbukti jalan.
if [ "$HAD_BIN" = 1 ]; then
  if ! mv "$BACKUP_BIN" "$BIN.bak"; then
    KEEP_BACKUP=1
    fail "binary baru v$TARGET_VERSION terpasang, tapi backup lama gagal dipindah ke $BIN.bak; backup ada di $BACKUP_BIN" \
      "Simpan manual: mv $BACKUP_BIN $BIN.bak"
  fi
  BACKUP_BIN=""
  chmod 755 "$BIN.bak" 2>/dev/null || true
  if ! mv "$TMP_VERBAK" "$VERFILE.bak"; then
    fail "binary baru v$TARGET_VERSION terpasang dan $BIN.bak tersimpan, tapi VERSION.bak gagal dipasang." \
      "Tulis manual versi backup v$BACKUP_VERSION ke $VERFILE.bak"
  fi
  TMP_VERBAK=""
  chmod 644 "$VERFILE.bak" 2>/dev/null || true
  [ -n "$BACKUP_VER" ] && rm -f "$BACKUP_VER" 2>/dev/null
  BACKUP_VER=""
  fsync_path "$BIN.bak" || true
  fsync_path "$VERFILE.bak" || true
  fsync_path "$DIR" || true
  if ! write_update_backup_metadata; then
    printf 'PERINGATAN: metadata rollback %s gagal ditulis; install v%s tetap sukses dan VERSION.bak tetap ada, rollback dashboard mungkin perlu probe binary backup/manual.\n' \
      "$DATA_DIR/update-backup.json" "$TARGET_VERSION" >&2
  fi
fi

printf '%sOK%s terinstall v%s di %s\n\n' "$C_OK" "$C_OFF" "$TARGET_VERSION" "$BIN"
if [ "$SERVER_RUNNING" = 1 ]; then
  printf 'Server lama v%s sudah berhenti; install tidak auto-start.\n' "$HEALTH_VERSION"
fi
if [ "$HAD_BIN" = 1 ]; then
  printf 'Backup versi lama v%s disimpan: %s + %s\n' \
    "$BACKUP_VERSION" "$BIN.bak" "$VERFILE.bak"
  printf '%sRollback manual: ./nekorouter rollback (tukar exe dan backup, server di-restart terverifikasi)%s\n' \
    "$C_DIM" "$C_OFF"
fi
printf 'Jalankan versi baru:\n'
printf '  cd ~/nekorouter && termux-wake-lock && ./nekorouter\n'
printf 'Lalu buka http://127.0.0.1:%s/dashboard\n' "$PORT"
printf '%sPerintah lain: ./nekorouter status | stop | restart | log | update | rollback | doctor%s\n' "$C_DIM" "$C_OFF"
