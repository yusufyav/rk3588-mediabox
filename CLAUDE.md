# rk3588-mediabox — agent notes

## Kalıcı log ve araç yolları

`/tmp` geliştirme bilgisayarında ve cihazda tmpfs'tir; yeniden başlatmada
silinir. Bu projede log, kanıt ve yardımcı araç `/tmp`'ye konmaz.

- Geliştirme bilgisayarı: `/var/tmp/rk3588-mediabox/` (diskte)
  - `tools/` — derlenmiş yardımcı araçlar. Pinli wasm-bindgen:
    `tools/wbg-0.2.128/bin/wasm-bindgen`; deploy'da
    `MEDIABOX_WASM_BINDGEN` ile verilir. Yoksa:
    `cargo install wasm-bindgen-cli --version 0.2.128 --locked --root /var/tmp/rk3588-mediabox/tools/wbg-0.2.128`
  - `logs/<iş>/` — deploy logları, ekran görüntüleri, ölçüm çıktıları.
- Cihaz (Plus): `/root/mediabox-verify/<iş>/` — journal dökümleri, status
  örnekleri, ölçüm kanıtı. Ürün öneki `/opt/rk3588-mediabox` değildir.

## Git disiplini

Bu bölüm `AGENTS.md` ve `CLAUDE.md` içinde aynıdır; biri değişirse diğeri de
aynı şekilde değişir.

1. Git geçmişi ajan çalışma günlüğü değildir.
2. Deneme-yanılma çalışmaları working tree üzerinde yürütülür.
3. Başarısız prototipler için commit ve tag oluşturulmaz.
4. Görsel tasarımlar kullanıcı onayından önce commit edilmez.
5. Commitler tamamlanmış, doğrulanmış ve anlamlı değişiklikleri temsil eder.
6. Kullanıcı açıkça yetkilendirmeden commit, push, tag veya remote geçmiş
   değişikliği yapılmaz.

## Çalışma disiplini

- İlişkili değişiklikleri toplu gerçekleştir; her küçük değişiklik için derleme, test ve deploy yapma.
- Hedefli doğrulama yap; gereksiz işlem tekrarlarından ve kaynak tüketiminden kaçın.
- Geçici artefaktları asgari düzeyde üret, yalnız gerekli kanıtları sakla ve iş sonunda temizle.

## Codex incelemesi

"Codex ajanına review ver" denince oturum kullanıcının hâkim olacağı biçimde
açılır; kullanıcı yalnız izlemez. Kullanıcı oturumu kendi terminalinde
`codex resume <id>` ile açık tutar ve kapatmaz; turları ajan göndermeye devam
eder.

- Kullanıcının `codex` TUI'si yerel app-server daemon'unun istemcisidir;
  oturumun tek yazarı daemon'dur. Ajan da aynı daemon'a istemci olarak bağlanır:
  `codex exec --remote unix:// ...`. `unix://` daemon'un kontrol soketidir
  (`~/.codex/app-server-control/app-server-control.sock`).
- İlk tur: `codex exec --remote unix:// --json -o <rapor> - < <prompt>`. Kimlik
  JSON çıktısındaki `thread_id`; kullanıcıyla paylaş, kullanıcı
  `codex resume <id>` ile oturumu açar.
- Sonraki turlar: `codex exec --remote unix:// --json -o <rapor> resume <UUID> - < <prompt>`.
  Tur kullanıcının ekranında akar; kullanıcı durdurabilir ya da yön verebilir.
- `--remote` ile kullanılmaz: `codex exec resume` (ikinci yazar açar; "thread
  already has an active writer" hatası) ve `-s` gibi ajan ayarları
  (reddedilir; sunucunun ayarı geçerlidir). Salt okunurluk prompt'ta açıkça
  yazılır.
- Prompt'lar ve raporlar repoya konmaz:
  `/var/tmp/rk3588-mediabox/logs/reports/`. İnceleme yalnız KABUL ile kapanır.
