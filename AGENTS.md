# rk3588-mediabox — agent rules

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
