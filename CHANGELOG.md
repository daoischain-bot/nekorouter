# Changelog

## 0.1.0 (2026-12-18)

- Ganti nama total jadi NekoRouter: repo, folder install `~/nekorouter`,
  binary `nekorouter`, data `~/.nekorouter`, binary rilis
  `dist/nekorouter-arm64`. Nama lama `9router-termux` hanya tersisa di
  jalur migrasi dan atribusi upstream.
- Installer memigrasi data lama: server lama dihentikan lewat perintah
  stop binary lama sendiri, backup pengaman dibuat, lalu data dan
  folder install dipindah ke nama baru. Data lama dan baru sama-sama
  ada = installer menolak, tidak menggabungkan atau menghapus.
- Binary baru menemukan data lama sebelum migrasi, proof health dan
  token operasi lama tetap diterima supaya stop/update/rollback lintas
  versi terverifikasi.
- README diselaraskan dengan project custom saja, badge CI repo baru,
  tabel Markdown, Quick Start satu alur.

## 0.12.1 (2026-12-18)

- Migrasi key lama tahan duplikat: key yang sama persis sudah ada di
  custom tujuan tidak lagi menggagalkan pemindahan diam-diam.
- Arsip key lama dijelaskan di README dan dashboard berlabel arsip
  lama ber-base-URL kosong.
- API pool, status, dan pencarian hanya mengenal custom provider.

## 0.12.0 (2026-12-18)

- Hanya custom provider: Add Key hanya form custom provider (nama,
  prefix, base URL, API key, format, model), Pool Key hanya custom
  provider yang sudah ditambahkan, dan model aktif hanya dari custom
  provider. Nama model memakai bentuk `prefix/model`.
- Key lama yang bukan custom tidak dihapus: menjadi custom provider
  nonaktif ber-base-URL kosong, cookie lama tersimpan sebagai key
  nonaktif. Isi base URL lalu aktifkan untuk memakai lagi.
- Folder katalog lama, dokumen pembanding dan sinkronisasi lama, serta
  script sinkronisasi dihapus dari repo. README dan dokumen lain
  dibersihkan mengikuti arah custom saja.

## 0.11.1 (2026-12-18)

- Perbaikan bug tampilan Model: baris virtual tingginya 68px padahal
  badge passthrough dan tanpa harga membungkus dua baris, isinya
  meluber menimpa nama model baris berikutnya. Baris sekarang 120px,
  nama model dan tombol Salin di baris pertama, badge selebar penuh
  di bawahnya, badge Provider dobel dihapus, label dipendekkan jadi
  "Di luar katalog".
- QC visual diperbaiki akarnya: mock tes lama cuma 4 model tanpa badge
  passthrough/harga dan pemeriksaan hanya overflow horizontal, jadi
  bug ini lolos 11/11. Tes sekarang memakai 457 model seperti data
  asli, mencari "Free" dan menggulir daftar virtual sebelum
  screenshot, mendeteksi tumpang tindih vertikal isi baris yang
  meluber keluar wadahnya, dan berjalan di lebar 320, 390, 430 mode
  gelap, dan 768 dengan kartu Pool terbuka. Tes baru terbukti gagal
  pada layout lama (meluber 47px di lebar 390) dan lulus pada layout
  baru.

## 0.11.0 (2026-12-18)

Perbaikan menyeluruh Fase A+B+C atas audit v0.10.1, disetujui Jack
sekali jalan. Fitur yang dihapus pada 0.10.0 (OAuth, PIN, password
master, Headroom, export/import) tetap dihapus.

Perbaikan review putaran 2 di atas 0.11.0 yang sama:

- Hardcap token key gateway: estimasi output dikalikan `n` di semua
  jalur (chat, responses, messages, compact, media); `n` dan
  `max_tokens`/`max_completion_tokens`/`max_output_tokens` tidak valid
  (negatif, nol, pecahan, string, terlalu besar) ditolak 400 sebelum
  upstream disentuh.
- Pricing: prefix custom dan prefix lain dinormalisasi ke bentuk
  kanonis saat simpan dan lookup; entri lama
  dimigrasi saat start, bentuk kanonis menang bila bentrok.
- Header sensitif mencakup session/private/credential/signature/
  `api_key` underscore dan sejenisnya di redaksi log, penyamaran
  dashboard, dan strip saat origin custom berubah atau diuji ke host
  baru.
- Media jujur: adapter benar untuk embeddings format Gemini, search
  khusus, search dengan parameter wajib, dan speech/voices dengan
  header key khusus; layanan media/search tanpa adapter yang terbukti,
  provider tanpa `jenis layanan`, dan search dari provider chat tanpa
  adapter search khusus menjawab 501 sebelum kredensial dipakai,
  bukan menebak format.
  Combo transkripsi multipart jalan; voices/search boleh provider
  saja dan tetap kena restriksi key gateway.
- `doctor` sama dengan status dashboard untuk konfigurasi khusus
  provider yang belum diatur. Nama combo tidak boleh menimpa prefix provider atau
  nama model; bulk `Bearer` saja dan label terlalu panjang gagal per
  entri; `allowed_providers` mengenali `custom:id`; web fetch kena
  restriksi dan limit key gateway; rollback metadata versi >= 0.9
  wajib lulus probe binary, file bukan ELF ditolak.

Perbaikan review putaran 3 di atas 0.11.0 yang sama:

- Hardcap usage tercatat tidak mengecil dari reservasi: chat `n>1`,
  media, transkripsi, dan jalur lama tanpa usage upstream dicatat
  estimasi reservasi penuh, semua choices dihitung; usage yang
  benar-benar dilaporkan upstream tetap dicatat apa adanya.
- Batas output client dari semua alias (`max_tokens`,
  `max_completion_tokens`, `max_output_tokens`, `maxOutputTokens`,
  `num_predict`, bentuk nested Gemini/Ollama/format khusus) diteruskan ke
  Anthropic, Gemini (`candidateCount` untuk `n>1`), Ollama
  `num_predict`, format khusus, Responses, dan compact; alias konflik
  memakai nilai terkecil.
- Header sensitif mencakup segmen `key` dan bentuk menyatu
  accesskey/secretkey/appsecret/apisecret dan sejenisnya di redaksi,
  penyamaran dashboard, dan strip saat origin custom berubah.
- Pricing alias case dan `custom:01` dinormalisasi kanonis termasuk
  saat hapus; prefix custom tidak boleh tabrakan combo, prefix lain,
  atau nama model; `api_set_key` dengan `Bearer` duplikat membangunkan
  key lama, bukan 500.
- Voices/search provider saja adalah operasi provider: izin model
  spesifik tidak cukup, perlu `allowed_providers` atau wildcard
  provider. `/v1/models` menampilkan `passthrough_providers` dan
  `GET /v1/models/{id}` konsisten dengan yang bisa di-chat, termasuk
  custom tanpa daftar model.
- Edit label pool divalidasi; bulk/pricing/IDR berbatas; endpoint
  tulis pricing/settings/combo/pool/logs/alert kena locked guard.
  Auth Bearer tidak peka huruf dan menerima tab; nama header custom
  divalidasi. Rollback memverifikasi klaim VERSION/VERSION.bak/
  metadata dengan probe/hash isi binary, hasil probe menang.

Perbaikan review putaran 4 di atas 0.11.0 yang sama:

- Header sensitif mencakup segmen titik/plus/tilde dan akhiran
  key/token/secret/password/auth/credential/session/private/
  signature di redaksi log, penyamaran dashboard, dan strip origin.
- `best_of`, `max_new_tokens`, `max_tokens_to_sample`, dan
  `max_length` divalidasi, dinormalisasi ke batas kanonis, dan ikut
  estimasi hardcap; alias tidak diteruskan mentah ke upstream.
- Usage parsial (hanya total/prompt/completion) di-floor per
  komponen ke estimasi dan reservasi; tanpa `max_tokens`, default
  4096 diinjeksikan ke upstream chat semua format. Estimasi media
  dan transkripsi mengikuti durasi/ukuran file, bukan 8192 datar.
- Pricing provider/model tidak peka huruf saat simpan, lookup, dan
  hapus; hitungan tersimpan/terhapus hanya baris yang benar-benar
  berubah. Rollback menolak `.bak` bukan ELF walau diklaim legacy.
- Wildcard voices/search konsisten dengan pola allowed_models,
  pencarian Add Key per kata, laporan bulk duplikat tidak dobel,
  dan combo legacy bermember model telanjang tampil serta kena
  restriksi lewat leaf kanonisnya.

Perbaikan review putaran 5 di atas 0.11.0 yang sama:

- Reservasi USD hardcap memakai lookup pricing ternormalisasi case
  provider/model (dan alias prefix/`custom:01` dikanoniskan), sama
  seperti usage/analytics: target `OpenAI/GPT-4O` kena harga
  `openai/gpt-4o`, bukan tarif default yang lebih kecil.
- Header `x-pass`/`pass-word` sensitif di redaksi, penyamaran
  dashboard, dan strip origin; `bypass`/`compass` tidak ikut kena.
- Multiplier bersarang `parameters.best_of`,
  `generationConfig.candidateCount`, dan `num_return_sequences`
  divalidasi 1..=128, ikut pengali estimasi hardcap, dan
  dibuang/dikanoniskan ke `n`/`best_of` sebelum diteruskan.
- Rollback menolak `.bak` ELF terpotong, salah arch, header/ukuran
  tidak wajar, atau segment melewati akhir file walau diklaim
  legacy oleh metadata/`VERSION.bak`, di CLI dan dashboard.
- Estimasi media menghitung `num_images`/`num_outputs`/
  `num_videos` dan `duration_ms` (termasuk bentuk `input`/
  `parameters`), divalidasi sama seperti `n`; `allowed_models`
  tidak peka huruf, konsisten dengan `allowed_providers`/pricing.

Perbaikan review putaran 6 dan 7 di atas 0.11.0 yang sama:

- Reservasi USD media memakai ekspansi media persis eksekusi; owner
  pool `custom:01` dikanoniskan; multiplier `input.*` dan `*.n`
  bersarang ikut hardcap; nama combo unik tidak peka huruf; header
  `pwd`/`pin`/`otp`/`access-code`/`userpass` sensitif; transkripsi
  multipart menolak field model/duration duplikat.
- Alias media camelCase dan durasi divalidasi dan ikut estimasi;
  search khusus memakai body whitelist ternormalisasi; rollback
  mewajibkan ELF PT_LOAD executable dan entry masuk akal; allowed
  `custom:id/model` dan wildcard provider konsisten; panjang entri
  allowed dibatasi. Review putaran 7 bersih dari temuan tinggi/kritis.

- Pool Key hanya menampilkan provider yang benar-benar punya key
  tersimpan; provider kosong tidak dibuatkan kartu. Add Key punya
  pencarian. Atur tetap lima bagian: Hemat
  Token, Data, Key Gateway, Update, Notifikasi. Combo memakai
  `members` konsisten di dashboard, API, dan preview.
- CLI `update` lewat server tidak lagi mengunduh binary dua kali: CLI
  mengambil metadata trio (VERSION+hash) saja, server mengunduh
  binary sekali dan memverifikasi trio penuh. `already_latest` hanya
  sukses bila proses dan hash exe sama target, tanpa klaim restart.
  Batas tunggu update 15 menit dan timeout dilaporkan jujur sebagai
  hasil belum diketahui, bukan gagal pasti. Update langsung/offline
  dan install ulang versi identik tidak menimpa backup rollback lama.
- Perintah baru `./nekorouter rollback`: tukar exe dan binary
  backup secara reversibel, versi backup dibuktikan dari metadata
  hash-cocok/VERSION.bak/probe, server di-restart terverifikasi, dan
  start gagal menukar balik otomatis.
- `doctor` menghitung provider aktif dengan definisi yang sama
  seperti dashboard (key sehat, tanpa auth, custom
  aktif; cooldown = istirahat) dan parsing `df -kP` aman untuk nama
  filesystem/mount ber-spasi. `status` yang proof-nya gagal menyebut
  jelas status tidak terverifikasi dan penyebab umumnya. `help` dan
  `version` tidak ditolak env tidak valid. `log` menampilkan
  timestamp UTC tiap baris.
- Tes visual default mengetes dashboard asli (bukan preview basi)
  dengan mock kaya dan memeriksa Pool hanya berkey (tiga provider
  contoh), pencarian Add Key, Atur lima bagian, dan
  members combo. Preview diperbarui dari dashboard asli v0.11.0
  dengan data contoh yang sama.

## 0.10.1 (2026-12-18)

Perbaikan temuan review v0.10.0.

- Cleanup destruktif v0.10.0 (PIN, tabel OAuth, legacy provider_keys,
  api_key custom) sekarang membuat backup pengaman
  `pre-v010-cleanup-*.sqlite` sekali sebelum pertama kali jalan. Bila
  backup gagal, cleanup ditunda dan data lama tidak dihapus, server
  tetap jalan dan dicoba lagi pada start berikutnya. Backup
  pre-migrate/pre-cleanup dilindungi dari rotasi backup.
- Pool Key: pilih semua hanya memilih key yang terlihat/lolos
  pencarian, hitungan tombol sama dengan yang benar-benar dikenai
  aksi massal, dan nonaktifkan massal minta konfirmasi menyebut
  jumlah. Hasil Hapus/Nonaktifkan massal jujur bila sebagian gagal:
  toast menyebut yang berhasil, yang gagal, dan seleksi gagal
  dipertahankan.
- Konfigurasi lama: GET yang gagal tidak lagi
  disimpan sebagai kosong, dicoba lagi saat kartu dibuka, input dan
  tombol simpan nonaktif sampai konfigurasi termuat, dan PUT
  konfigurasi lama merge (field kosong tidak menghapus nilai lama,
  hanya null eksplisit yang menghapus). Validasi
  api_version/region/location konsisten antara simpan dan runtime.
- Guard database terkunci konsisten: hapus/edit/bangunkan key pool,
  hapus key provider, hapus custom, update/hapus/pause gateway, dan
  PUT konfigurasi lama ditolak 423 selama migrasi dekripsi belum
  selesai.
- Migrasi parsial pulih: marker mode enkripsi tanpa salt/verifier
  dengan semua nilai plaintext dibersihkan otomatis. Duplikat
  kredensial yang bertabrakan UNIQUE sesudah dekripsi digabungkan
  dalam transaksi migrasi dan dilaporkan, bukan error SQLite mentah
  berulang.
- Draft konfigurasi Pool tidak hilang saat render ulang.
  Pesan basi tab Provider diganti Pool Key, doctor membaca
  salt/verifier enkripsi, pencarian provider tanpa key menampilkan
  kartunya, timeout panel migrasi 180 detik, dan format Ollama ada
  di form Add Key.

## 0.10.0 (2026-12-18)

Revisi dashboard terkunci Jack, lalu review/debug/optimasi berulang.

- Pool Key: kartu per provider dropdown terlipat semua dari awal,
  checkbox tiap key, pilih semua per kartu, aksi massal Tes,
  Nonaktifkan, dan Hapus terpilih lewat `POST /api/pool/bulk`
  (transaksi, id provider lain ditolak, laporan per key, konfirmasi
  hapus menyebut label). Menu titik tiga dropdown fixed tidak
  terpotong kartu.
- Navigasi Status, Model, Add Key, Pool Key, Lainnya. Tab Provider
  dihapus; Add Key berisi form custom provider lengkap. Konfigurasi
  konfigurasi lama pindah ke kartu Pool Key provider
  terkait.
- Atur lima bagian: Hemat Token (RTK, Caveman, Ponytail, pxpipe
  dengan deskripsi jelas), Data (backup dan restore), Key Gateway,
  Update, Notifikasi.
- Dihapus atas keputusan Jack: PIN dashboard, password master dan
  enkripsi database, OAuth, Headroom, round-robin global, dan
  export/import. Database kembali plaintext seperti 9Router asli,
  dilindungi permission 0600, bind loopback, dan API key lokal.
- Migrasi database lama terenkripsi: panel sekali di dashboard atau
  env `MASTER_PASSWORD` saat start mendekripsi permanen ke plaintext
  dengan backup pengaman dulu; password salah ditolak tanpa merusak
  data. Token OAuth lama dinonaktifkan aman, tidak dihapus.

## 0.9.0 (2026-12-18)

Paket UI CLI, lalu review/debug/optimasi berulang.

- Perbaikan hash install: install.sh tidak lagi menyimpan SHA256 mati.
  Binary, dist/VERSION, dan dist/SHA256SUMS.txt di-commit CI sebagai trio
  atomik; hash mengikat binary dan versi. Install dan auto-update
  mengunduh trio itu, mengulang bila CDN raw menyajikan versi campur,
  fail-closed bila versi/hash tidak terbaca, dan menolak downgrade.
  Ini menutup kegagalan install v0.8.0 saat hash script tertinggal satu
  versi dari binary.
- Progress install ringkas satu baris, error satu baris merah plus cara
  memperbaikinya, tanpa dump hash panjang.
- Banner Termux: versi kecil di bawah banner rata kanan, tidak ada baris
  NekoRouter vX.Y.Z. API key lokal tetap tampil utuh, log berwarna.
- Perintah CLI baru: status, stop, restart, log, update, doctor, help,
  version. Pidfile identitas PID/start-time/exe/port/DATA_DIR, socket
  listening diverifikasi milik proses itu, health challenge HMAC sebelum
  API key lokal dikirim, stop hanya gateway sendiri, restart background
  dengan server.log 0600, operation lock bersama install/update/restart,
  update supervisor terverifikasi health/versi/PID dengan rollback,
  doctor cek port/data/key/provider/disk/wake-lock.
- Regression test install hash sinkron dengan mock CDN campur, workflow
  CI install, test banner versi bawah kanan dan CLI.

## 0.8.0 (2026-12-18)

Semua kekurangan audit dikerjakan, lalu review/debug/optimasi berulang.

- Notifikasi Status bisa ditutup per notifikasi (tombol x), persisten di
  database, muncul lagi bila kondisi berubah; notifikasi kritis muncul
  lagi setelah 6 jam. Tombol di Atur menampilkan lagi yang ditutup.
- Enkripsi password master: Argon2id + ChaCha20-Poly1305 (crate teruji),
  mengenkripsi pool key, gateway key, cookie, header custom, dan token
  OAuth termasuk metadata. Backup otomatis sebelum migrasi/rotasi/mati.
  Mode tanpa password tetap jalan. Password hilang berarti kredensial
  terenkripsi tidak bisa dipulihkan. Chat dibalas 423 saat terkunci;
  buka kunci di Atur atau env MASTER_PASSWORD saat start. API key lokal
  tetap plaintext supaya banner dan login dashboard jalan sebelum unlock.
- OAuth ramah HP di Atur dengan peringatan ToS: device code, login
  browser + tempel token, PKCE + tempel callback/code, dan tempel
  token dari desktop. Token masuk Pool Key, refresh otomatis sebelum
  kedaluwarsa, cooldown dan statistik sama seperti key. Satu executor
  chat berprotokol khusus belum aktif, tokennya tersimpan saja.
- Executor lama HTTP langsung untuk beberapa
  layanan web, termasuk yang memakai proof-of-work; satu layanan
  sering ditolak karena fingerprint TLS. Layanan yang butuh
  Playwright DOM upstream tidak jalan di Termux, satu lagi media
  saja.
- Token saver: filter RTK spesifik git status/pytest/go test, Headroom
  klien opsional ke server eksternal pilihan user (fail-open), Caveman,
  Ponytail, pxpipe memadatkan data-uri gambar di konteks lama (pesan
  terakhir utuh untuk vision).
- Endpoint sisa: POST /v1/videos/generations, POST /v1/videos,
  GET /v1/audio/voices, POST /v1/web/fetch (SSRF guard termasuk DNS
  rebinding), POST /v1/messages/count_tokens (estimasi lokal),
  POST /v1/responses/compact, POST /mcp (initialize, tools/list,
  tools/call list_models dan chat, hormati batas key gateway).
- Auto-update manual dari Atur: cek versi, unduh binary, verifikasi
  SHA256 dan ELF, backup binary lama, ganti, restart, rollback.
  Tidak pernah update diam-diam.
- Sinkronisasi upstream: fork, script sinkronisasi, dan laporan
  pembanding katalog ditambahkan.
- Tes visual otomatis scripts/visual_test.py + workflow visual.yml:
  screenshot mobile 390x844 semua tab, cek overflow, teks teknis bocor,
  tab hilang, error console. Overflow nav Status diperbaiki.

## 0.7.0 (2026-12-18)

Backend untuk dashboard berikutnya; tampilan menyusul terpisah.

- PIN dashboard opsional 4 sampai 12 digit: hash PBKDF2-HMAC-SHA256
  60.000 iterasi dengan salt acak, tidak pernah plaintext di database.
  Endpoint `GET /api/pin/status`, `POST /api/pin/set` (ganti PIN wajib
  PIN lama atau sesi unlock hidup), `POST /api/pin/disable`, dan
  `POST /api/pin/verify` yang memberi unlock token acak di memori
  (header `X-Pin-Unlock`, kedaluwarsa 12 jam). Lima percobaan gagal
  dalam 5 menit mengunci verifikasi 60 detik. PIN hanya mengunci UI;
  API tetap dijaga API key lokal supaya klien API dan playground tidak
  ikut terkunci.
- Backup database otomatis dan manual di folder `backups` di samping
  `data.sqlite`, memakai `VACUUM INTO` yang konsisten walau WAL aktif,
  permission 0600, rotasi simpan 7. Otomatis dibuat saat start dan
  dicek berkala tiap 6 jam bila backup terakhir lebih dari 24 jam.
  Endpoint `GET /api/backups`, `POST /api/backups`, dan
  `POST /api/backups/restore` dengan validasi nama anti path traversal,
  cek integrity dan skema, backup pengaman `pre-restore-*` sebelum
  menukar file, restore langsung tanpa restart, dan API key lokal yang
  sedang dipakai dipertahankan.
- Pencarian global `GET /api/search?q=` untuk provider, model aktif dan
  katalog, pool key (label dan pemilik saja, key tampil tersamar dan
  tidak bisa dicari), combo, dan custom provider. Maksimal 30 hasil,
  10 per jenis, tiap hasil membawa `tab` tujuan.
- Pool priority reorder `POST /api/pool/keys/:id/move` dengan
  `direction` up/down untuk tombol panah; urutan owner dinormalisasi
  ke prioritas 0, 10, 20, dan seterusnya supaya tukar tetap bekerja
  walau prioritas awal sama. Di tepi daftar hasilnya `moved:false`.
- `/api/status` menambah `quota_warnings` (kuota habis `empty` dan
  menipis `low`), `alerts` gabungan pool menipis dan kuota dengan
  level critical/warning dan tab tujuan, `pool_summary`, serta status
  `pin`, `backups`, dan `encryption` untuk ditampilkan menonjol.
- Playground tidak butuh endpoint baru: frontend memakai
  `POST /v1/chat/completions` dengan `stream:true` dan API key lokal,
  daftar model dari `GET /api/models`. Jalur streaming yang sama sudah
  teruji untuk format OpenAI, Anthropic, Gemini, dan Ollama.
- Enkripsi kredensial password master BELUM diaktifkan, dan ini
  keputusan sadar, bukan kelupaan. Jalur baca/tulis key tersebar
  sebagai SQL langsung di banyak tempat, `UNIQUE(owner, api_key)` dan
  lookup key gateway mengandalkan plaintext, dan binary ini belum
  punya AEAD/KDF teruji. Mengaktifkan setengah jadi berisiko mengunci
  seluruh key. Fondasi aman yang masuk: marker `encryption_mode`
  di database untuk deteksi migrasi kelak dan
  `GET /api/encryption/status` yang melaporkan jujur
  `enabled:false`. Perlindungan saat ini: bind loopback, API key
  lokal, permission file 0600, PIN UI, dan backup rotasi.

## 0.6.2 (2026-12-18)

- Pool Key: satu provider satu kartu. Header kartu berisi nama provider,
  jumlah key sehat, strategi rotasi dan sticky, tombol Tambah key dan
  Tes semua key. Token-token berbaris ringkas di dalam kartu dengan
  label, key tersamar, status, statistik, dan tombol Lihat/Tutup,
  Salin, Tes, Nonaktifkan/Aktifkan, Edit, Hapus, Bangunkan.
- Tampilan Termux berwarna: banner NekoRouter besar berwarna amber,
  Base URL, Dashboard, API key lokal tampil utuh setiap start, path
  Data, lalu Log berwarna per request. Warna mati otomatis bila output
  bukan TTY atau NO_COLOR diset. Key provider tidak pernah dicetak.
- install.sh menghentikan server lama dengan aman sebelum menimpa
  binary, jadi update tidak lagi tertahan proses versi lama.

## 0.6.1 (2026-12-18)

Perbaikan UI dari screenshot Jack.

- Kartu provider dibersihkan: deskripsi teknis katalog dan daftar
  model tidak lagi ditampilkan. Kartu cukup nama, prefix, format,
  jumlah akun, badge status, dan aksi isi key atau konfigurasi khusus.
  API provider juga tidak lagi mengirim notes dan base_url teknis.
- Tambah custom provider: tombol Ambil model dari Base URL memanggil
  endpoint model umum per format (OpenAI-compatible, Anthropic,
  Gemini) dengan normalisasi Base URL, hasilnya daftar centang yang
  mengisi kolom Model dan tetap bisa diedit manual.
- Pool Key jadi satu daftar tunggal semua provider dengan badge
  provider per kartu, pencarian, filter provider, dan panel strategi
  ringkas saat satu provider dipilih. API pool menambah daftar datar
  `keys` dengan `owner_name`.

## 0.6.0 (2026-12-18)

Perbaikan full review, debug, dan optimasi dari 0.5.0.

### Penting: rotasi key lama

Versi lama membuat API key lokal dan key gateway dari RNG lemah berbasis
waktu dan PID, jadi key lama sebaiknya dirotasi. Key lokal: jalankan sekali
dengan `ROTATE_LOCAL_KEY=1 ./nekorouter`, key baru dicetak sekali saat
itu. Key gateway lama: hapus dan buat ulang dari dashboard. Key provider
dari upstream tidak terpengaruh.

### Keamanan dan kebenaran

- Semua key dan session dibuat dari `/dev/urandom` 32 byte. Perbandingan
  key constant-time, rate limit kegagalan auth, Host bukan loopback
  ditolak, header CSP, X-Frame-Options, nosniff, dan no-store untuk
  respons secret, reveal, dan export.
- Deadlock refresh kuota dan health bila ada custom provider diperbaiki.
- Restriksi key gateway berlaku juga untuk media tanpa field `model`
  (model efektif dari field `provider`), usage media teratribusi ke key
  gateway yang benar.
- Limit key gateway memakai reservasi request berjalan, usage streaming
  diminta lewat `stream_options.include_usage` dan dicatat di akhir
  stream, model tanpa pricing memakai biaya default konservatif untuk
  limit USD, bukan nol.
- Pool API Key satu sumber kebenaran: migrasi legacy sekali saja, key
  pool yang dihapus tidak bangkit lagi setelah restart, hapus key juga
  membersihkan statistik, kuota, dan health terkait.
- Export tanpa `include_keys` meredaksi header custom sensitif. Import
  menghormati `enabled`, memvalidasi owner dan strategy, remap owner
  custom ke id baru, dan ikut membawa pricing, kurs, dan provider config.
- Provider gratis yang sudah ditutup upstream ditandai tidak aktif
  dan duplikatnya disembunyikan, tidak lagi pura-pura didukung.
- SSRF dan traversal nama model: segmen model di-percent-encode, base URL
  dengan userinfo atau fragment ditolak, redirect upstream dimatikan
  supaya header key tidak terbawa lintas host, header custom berbahaya
  tidak diteruskan.
- Validasi input menyeluruh: limit dan harga negatif ditolak, period
  gateway enum, priority dan RPM diclamp, member combo divalidasi dan
  didedup, prefix custom tidak bisa menimpa prefix lain, set key
  jalur lama ditolak dengan pesan jelas.
- Error upstream meredaksi pola key, mask key lebih ketat (3 awal, 2
  akhir), API key lokal hanya dicetak saat pertama dibuat atau dirotasi.
- Body request dan upstream dibatasi 32 MB, index tool-call diclamp,
  deadline total request 240 detik, maksimal 12 percobaan fallback,
  semaphore konkurensi upstream 32, Retry-After diclamp maksimal 1 jam
  dan hanya untuk 429/503, error fatal berhenti mencoba key lain.
- HTTP 200 dengan body error dan event error SSE tidak lagi dianggap
  sukses.
- `DATA_DIR` di storage bersama Android ditolak secara default karena
  database berisi key; override eksplisit `ALLOW_SHARED_DATA_DIR=1`.
  Permission data dir 0700 dan file database 0600, kegagalan permission
  diperingatkan keras, bukan ditelan.
- Dashboard: buat dan edit key gateway berfungsi (expires epoch detik,
  jam lokal), toast tidak menampilkan key utuh, reveal key tertutup
  otomatis 30 detik, logout dan 401 membersihkan DOM dan state, header
  custom sensitif teredaksi, hapus key provider menyebut jumlah key,
  kuota tidak menampilkan angka palsu, cache tab diinvalidate antar
  mutasi, draft input dipertahankan, sukses simpan tidak dilaporkan
  gagal hanya karena reload gagal, hapus baris pricing benar-benar
  terhapus, semua panggilan API punya timeout, kartu provider jujur
  untuk media, deep link semua tab bekerja.

### Fungsional

- Transcriptions menerima multipart raw dan meneruskannya, model diganti
  ke model upstream.
- Tes key konfigurasi khusus yang benar: lewat daftar model endpoint
  sendiri atau daftar model resmi bila tersedia; yang tidak bisa
  dites lewat daftar model divalidasi formatnya dan dinyatakan
  begitu, bukan mengirim kredensial JSON sebagai Bearer ke URL salah.
- Model aktif custom lama tanpa konfigurasi wajib
  tidak lagi tampil aktif.
- Console log mencatat auth gagal, model tidak ditemukan, dan pool
  kosong atau cooldown.
- `GET /healthz` untuk liveness tanpa auth, graceful shutdown Ctrl-C
  dan SIGTERM.
- Refresh model dinamis provider terkait non-blocking dengan
  singleflight, negative cache, dan stale cache; chat tidak menunggu.
- Token lama di-cache, signing di
  `spawn_blocking`.

### Optimasi

- SQLite WAL, synchronous NORMAL, busy_timeout, indeks usage dan pool,
  record hasil satu transaksi, agregasi gateway dan analytics dengan
  pricing preload, cache settings, custom, dan combo, HashMap provider,
  query pick pool digabung dengan reservasi RPM atomik, clone body per
  percobaan dikurangi, aggregate SSE tidak lagi O(n kuadrat), RTK satu
  pass dengan Cow, dashboard di-embed sebagai gzip
  dengan ETag, reqwest gzip, fitur tokio dipersempit, dependensi anyhow
  dan dead code dibersihkan, refresh kuota dan health konkuren terbatas
  6, timeout berlapis connect, request, dan deadline total.
- `panic=abort` sengaja tidak dipakai supaya recovery lock dan handler
  tetap bekerja; ukuran binary dijaga lewat strip, LTO, dan gzip embed.

## 0.5.0 (2026-12-17)

Desain dashboard NekoRouter, tab Kuota, executor konfigurasi khusus,
tab Key Gateway, usage analytics dan pricing, health check, dan tab
Log. OAuth sengaja tidak dikerjakan.
