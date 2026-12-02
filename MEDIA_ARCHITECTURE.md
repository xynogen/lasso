# Arsitektur media Lasso — audit keadaan saat ini

Status: **deskripsi dan audit, bukan implementasi perbaikan**. Dokumen ini membedakan perilaku yang ada dari perilaku yang diminta. Bukti utamanya adalah kode yang disebut di tiap bagian; dua gambar pengguna memperlihatkan lagu yang sama dengan cover di Lasso tetapi tanpa cover pada kartu media Android. Belum ada pengujian langsung Android untuk perbaikan apa pun.

## Batas sistem dan alur yang ada

```text
PC Linux / player MPRIS
  ├─ src/platform/linux.rs::track → Track → ComputerSource (poll 1 s)
  │    → CoverImage::of(cover lokal ATAU Covers::get/iTunes)
  │    → MediaBar → kartu Home / bar / tray Lasso
  └─ kdeconnect-core::plugins::mpris (discovery 2 s + watcher MPRIS)
       → MprisPlayer::from_player(mpris:artUrl asli)
       → paket kdeconnect.mpris → Android meminta albumArtUrl
       → handle_player_request → payload berkas → cache/kartu media Android

Android / player ponsel
  → paket MPRIS → AppState::Media → PhoneSource → MediaBar Lasso
  → URL art Android → permintaan payload → cache lokal → redraw
```

`src/live.rs::start` menjalankan engine Tokio di thread terpisah dan meneruskan `ConnectionEvent` ke thread UI. `install_media` memasang `PhoneSource` sebelum `ComputerSource`; `MediaBar::pick` mengambil sumber pertama yang mempunyai lagu, dan kontrol bar dikirim ke sumber yang sedang ditampilkan (`src/live/bar.rs:71–144`, `src/live.rs:144–175`). Ini **prioritas sumber lagu di UI**, bukan prioritas sumber cover untuk satu lagu. Android tetap menerima daftar player PC dari engine, terlepas dari lagu mana yang dipilih bar Lasso.

### Lagu PC dan cover PC di Lasso

`src/platform/linux.rs:92–157` membaca player lokal lewat MPRIS, mengecualikan mirror `KDEConnect_`, dan mengisi `Track` termasuk `art_file` hanya bila `mpris:artUrl` adalah file lokal yang ada. `ComputerSource` memilih player yang sedang bermain lebih dahulu, lalu player berjudul pertama; polling setiap 1 detik (`src/live/local_media.rs:20–89`). `ComputerSource::now` memanggil `CoverImage::of(track.art_file, covers, artist, title)` (`src/live/local_media.rs:108–131`).

Urutan cover yang **memang diminta**: **berkas cover player yang bisa dipakai → satu hasil fallback iTunes → tidak ada cover**. Implementasi UI sekarang memakai `own.or_else(|| covers.get(...))` (`src/live/art.rs:98–125`). `Covers` mencari iTunes di background, menyimpan hasil menurut `(artist, title)`, dan memicu redraw saat mendapat berkas (`src/live/art.rs:28–88,162–205`). `CoverImage` mendekode berkas dan mengingat path/ukuran/mtime untuk redraw. Jika `art_file` menunjuk berkas yang ada tetapi gagal didekode, `or_else` **tidak** mencoba fallback: prioritas saat ini berdasarkan keberadaan path, belum berdasarkan cover yang benar-benar bisa dipakai.

### Lagu PC dan cover PC di Android

Engine secara terpisah menemukan player lokal dan mengirim `Mpris::List`; Android lalu bisa meminta status tiap player. `MprisPlayer::from_player` membaca `mpris:artUrl` asli tanpa melihat hasil `Covers` UI (`crates/kdeconnect-core/src/plugins/mpris.rs:78–141,547–649`). Event Playing/Paused/Stopped/TrackChanged/Seeked memicu paket Info; polling 2 detik yang ada mengirim perubahan volume player saja (`mpris.rs:651–689`). Perubahan *hanya* pada art URL belum dijamin memicu Info; event `TrackChanged` dari dependency `mpris` tidak membandingkan art URL.

Saat Android meminta album art, `MprisRequest::handle_player_request` mengambil `albumArtUrl` dari permintaan, hanya menerima awalan `file://`, membuka path-nya dan mengirim payload (`mpris.rs:422–456`). URL pada paket payload diambil ulang dari metadata player, bukan wajib sama dengan URL permintaan. Selain tidak mengetahui fallback UI, jalur ini tidak memvalidasi bahwa path yang diminta adalah cover yang sedang diiklankan untuk player tersebut; ini batas keamanan yang harus dipertahankan/diperketat saat memperbaiki jalur kirim. Path `file://` di sini juga hanya dipotong prefix-nya, sedangkan UI punya dekoder URI di `src/state/format.rs:49–76`; path ter-escape dapat gagal dibuka. Perubahan path/isi dengan URL tetap berpotensi terlewat cache Android yang dikunci oleh URL (lihat `MprisPlugin.kt` / `AlbumArtCache.kt` KDE Connect Android); ini perlu tes, bukan asumsi bahwa mengirim ulang paket Info cukup.

**Kesimpulan audit:** klaim bahwa cover PC yang dilihat di Lasso pasti sama dengan cover yang diterima Android adalah **salah**. `Covers` dipakai PhoneSource dan ComputerSource **di UI**, bukan oleh pengirim MPRIS PC. Gambar pengguna membuktikan ketidaksamaan hasil pada satu lagu; gambar saja tidak membuktikan apakah cover tersebut berasal dari iTunes atau berkas player. Karena itu, perbaikan tidak boleh sekadar memaksa fallback untuk semua lagu atau membuat lookup iTunes kedua di engine.

### Lagu Android di Lasso

Engine meminta daftar player ponsel saat pairing/reconnect (`crates/kdeconnect-core/src/lib.rs:243–259` dan jalur reconnect). Paket Info memperbarui `AppState::Media`; URL art dari ponsel memicu permintaan payload, hasil unduhan disimpan dan hanya dipakai jika masih cocok dengan URL lagu saat ini (`crates/kdeconnect-core/src/plugins/mpris.rs:1052–1067`, `src/state/media.rs:49–105`). `PhoneSource` memakai berkas yang sudah diunduh atau fallback `Covers` bila belum ada (`src/live/bar.rs:250–279`). `src/state/events.rs:46–60,99–124` membersihkan media saat disconnect/player hilang dan memperbarui cover setelah transfer selesai. Ini alur **ponsel → Lasso**, bukan bukti bahwa cover PC dikirim ke Android.

### Kontrol dan dua arti volume

Tombol bar menuju sumber yang dipilih (`src/live/bar.rs:139–144`). Kontrol player PC memakai `platform::Players::control` dan MPRIS (`src/live/local_media.rs:93–159`, `src/platform/linux.rs:159–189`). Kontrol player ponsel memakai `AppEvent::SendMprisRequest` (`src/live/callbacks.rs:72–93`, `crates/kdeconnect-core/src/lib.rs:740–748`). Volume pada `Track`, bar, dan `MprisPlayer` adalah **volume player MPRIS**, bukan volume output/headset PC. Volume output PC mempunyai plugin `systemvolume` tersendiri yang membaca sink PulseAudio dan mengirim nilai sink PC ke Android (`crates/kdeconnect-core/src/plugins/systemvolume.rs`, `crates/kdeconnect-core/src/lib.rs:285–296,451–458`). Keduanya tidak boleh disatukan hanya karena sama-sama bernama volume.

## Arsitektur yang masuk akal untuk perbaikan cover

Satu keputusan cover **per player/lagu PC**, bukan per bar yang sedang terlihat; Android dapat menampilkan player PC yang tidak sedang dipilih Lasso. Baca metadata/player sekali untuk membentuk identitas lagu yang stabil; pilih cover dengan prioritas berkas player yang valid, kemudian **hasil cache/lookup iTunes yang sama**, lalu kosong. Asinkronnya tidak boleh menahan UI atau thread yang menerima paket. Ketika hasil fallback siap atau cover berubah, publikasikan keputusan terbaru ke kedua konsumen: Lasso mendekode path lokal, engine mengiklankan URL yang bisa diminta Android dan mengirim **berkas yang tepat sama** saat diminta. Identitas URL harus berubah jika isi cover berubah agar cache Android tidak mempertahankan gambar lama. Jangan buat resolver/fetch iTunes kedua di engine dan jangan mengirim path file PC sebagai sesuatu yang bisa dibaca Android secara langsung: protokolnya tetap metadata URL + permintaan + payload.

Batas tanggung jawab yang harus tetap jelas: `platform` membaca metadata/kontrol OS; pemilih cover mengelola prioritas dan satu cache hasil; UI merender keputusan itu; `kdeconnect-core` menangani protokol, pairing/izin plugin, dan transfer payload. Mekanisme konkret untuk membagikan keputusan ke engine **belum dipilih/diterapkan**; memasang state global atau menyalin resolver ke engine bukan solusi otomatis. Jika player tidak punya cover, tidak ada hasil iTunes, lookup gagal, atau berkas menghilang di antara pemilihan dan permintaan Android, tampilkan keadaan kosong/pertahankan laporan kesalahan secara jelas, jangan klaim gambar telah terkirim.

## Kriteria pembuktian sebelum menyebutnya beres

1. Tes urutan: cover player valid menang tanpa meminta iTunes; cover tidak ada/tidak dapat dipakai memakai **satu** hasil fallback; kedua gagal menghasilkan kosong.
2. Tes lintas batas: untuk player yang sama, berkas yang dipakai UI identik dengan berkas yang dikirim melalui permintaan/payload Android; termasuk saat fallback baru selesai dan Android sudah menerima status awal.
3. Tes perubahan: art URL berubah tanpa judul berubah, dan isi berkas berganti pada path/URL yang sama; Android harus menerima identitas cover baru, bukan cache lama. Permintaan URL lama atau path sembarang harus ditolak.
4. Tes tidak mencampur player PC dan mirror ponsel; tombol/volume player tetap terpisah dari system volume. Jalankan `sh scripts/check.sh` (fmt, Clippy `-D warnings`, tes, build, smoke Xvfb).
5. Verifikasi nyata di kartu media Android untuk lagu/cover yang ditunjukkan pengguna. Sebelum menjalankan engine live: backup `~/.config/kdeconnect`, jangan baca key/certificate, dan diff konfigurasi sesudahnya. Tes dan build saja **tidak** membuktikan tampilan Android.

## Temuan tambahan yang tidak disamakan dengan perbaikan

- `CoverImage::of` memilih path sebelum tahu apakah dekode berhasil; perlu definisi “cover player valid” dalam tes.
- `Covers` menyimpan miss sampai restart dan cache berdasarkan artist/judul, bukan identitas player/album; lagu bernama sama dapat berbagi fallback. Bukan bukti akar masalah pada gambar.
- `get_mpris_players(Some(name))` memakai identity, sementara UI mengendalikan player PC dengan bus name; dua instance dengan identity sama dapat ambigu (`mpris.rs:216–268`, `src/platform/linux.rs:99–109,159–161`).
- Jalur `CoreEvent::SendPaylod` mengirim melalui writer aktif; pemeriksaan pairing/izin plugin yang eksplisit di `CoreEvent::SendPacket` tidak terlihat pada cabang payload (`crates/kdeconnect-core/src/lib.rs:313–353`). Audit sebelum memakai jalur ini untuk sumber cover baru.

## Status perbaikan (2026-12-02)

Diterapkan sesuai `.pi/plans/mpris-cover.md`. Kriteria 1-4 dibuktikan tes dan `scripts/check.sh` hijau. Kriteria 5 (kartu media Android nyata) **belum** diverifikasi: butuh ponsel.

- Satu pemilih: `Covers::pick` (`src/live/art.rs`) dipakai jendela dan pengirim. Berkas player menang hanya bila bisa didekode (hasil dicache per path, ukuran, mtime); selain itu satu hasil lookup; selain itu kosong. Ini juga menutup temuan "`CoverImage::of` memilih path sebelum tahu dekode berhasil".
- Per player, bukan per bar: `ArtPublisher` (`src/live/local_media.rs`) mengirim `AppEvent::LocalArt { player, cover }` untuk tiap player PC yang berubah, termasuk saat lookup selesai belakangan.
- Engine (`plugins/local_art.rs`): URL `kdeconnect://lasso-art/<hash isi>` berubah bila isi berubah; path PC tidak dikirim. Info memakai URL ini, bukan `mpris:artUrl` mentah. Permintaan hanya dilayani bila URL sama persis dengan penawaran saat ini; URL lama dan path sembarang ditolak. Penawaran baru mengirim ulang Info.
- Mirror ponsel tidak ditawarkan: `Players::list` sudah menyaringnya (tes `the_phones_mirrored_players_are_not_local`).
- Tes: `the_phone_gets_the_cover_the_window_shows`, `the_url_follows_the_bytes_not_the_path`, `only_the_current_offer_is_served`.

Temuan yang belum ditangani: `get_mpris_players(Some(name))` memilih player menurut identity; dua instance dengan identity sama tetap ambigu (keduanya juga satu entri penawaran cover). `Covers` tetap mengingat miss sampai restart.
