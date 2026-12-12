# trueup

<img src="brand/logo.svg" alt="trueup logosu" width="72">

[![trueup-cli on crates.io](https://img.shields.io/crates/v/trueup-cli)](https://crates.io/crates/trueup-cli)

**Veritabanlarını satır satır karşılaştır, eşitleme SQL’ini incele ve gerektiğinde ters planla değişiklikleri geri al.** trueup, PostgreSQL, SQLite, MySQL, MariaDB ve SQL Server için Rust ile yazılmış bir komut satırı aracı; SQLite ve CSV dosyaları için [tarayıcıda da çalışır](https://trueup.korayoner.dev).

[İndir](https://github.com/onerkoray/trueup/releases/tag/v0.8.0) · [Tarayıcıda dene](https://trueup.korayoner.dev) · [Hızlı başlangıç](examples/quickstart/README.md) · [English](README.md)

Veritabanı taşımasını doğrulamak, test ortamını referans veritabanıyla karşılaştırmak veya farklı motorlardaki tabloları eşitlemek için kullanabilirsin. Rapor, yalnızca bir tarafta bulunan satırları ve eşleşen satırlarda değişen sütunları gösterir.

## Kurulum

GitHub Releases üzerinden **v0.8.0** arşivini indir, aç ve `trueup` ya da `trueup.exe` dosyasını PATH’e ekle. Windows x64, Linux x64 ve macOS Intel ile Apple Silicon paketlerinin yanında SHA-256 dosyaları da var. [Sürüm dosyaları](https://github.com/onerkoray/trueup/releases/tag/v0.8.0)

[crates.io üzerinden](https://crates.io/crates/trueup-cli) kurulum için Rust 1.89 veya üzeri ve SQLite derlemesi için bir C derleyicisi gerekir.

```sh
cargo install --locked trueup-cli --version 0.8.0
trueup --version
```

## İlk karşılaştırma

[SQLite örneği](examples/quickstart/README.md) iki yerel deneme veritabanı oluşturur. İlk adres referans kaynağı, ikinci adres eşitlenecek hedeftir.

```sh
trueup diff sqlite://prod.db sqlite://staging.db --plan sync.json
trueup plan show sync.json --sql
trueup plan inverse sync.json -o undo.json
trueup apply sync.json sqlite://staging.db
trueup diff sqlite://prod.db sqlite://staging.db
```

Değişen satırları geri almak için `trueup apply undo.json sqlite://staging.db` çalıştır. Ters plan da satırları denetler. İlk uygulamadan sonra çakışan bir değişiklik yapılmışsa geri alma durabilir.

`diff` çıkış kodları **0** fark bulunmadı, **1** fark bulundu, **2** hata. Atlanan tabloları rapordan kontrol et. Plan ve SQL dosyaları satır değerleri içerebilir.

## Motorlar ve sınırlar

| Motor | Destek |
| --- | --- |
| PostgreSQL 12+ | Karşılaştırma, plan ve uygulama. Doğrulamalı TLS için `sslmode=require`. |
| SQLite 3 | Karşılaştırma, plan ve uygulama. |
| MySQL 8.4 ve MariaDB 11.4 | InnoDB tablolarında karşılaştırma, plan ve uygulama. Doğrulamalı TLS için `require_ssl=true`. |

trueup her tarafı ayrı bir tutarlı anlık görüntü içinde okur. Ekleme işlemleri ebeveyn tablolardan, silmeler çocuk tablolardan başlar. Güncelleme ve silme sırasında desteklenen sütunların eski değerleri denetlenir. Bir denetim başarısız olursa işlem bütünüyle geri alınır. MySQL ve MariaDB’de tetikleyicili tablolar ve zincirleme yabancı anahtar eylemleri uygulama kapsamı dışındadır.

Varsayılan `cross-engine` profili zaman damgalarını mikrosaniye hassasiyetinde, kayan noktalı değerleri 15 anlamlı basamakla karşılaştırır. `--profile strict` daha sıkı karşılaştırma kurallarını seçer. SQL Server desteği yol haritasında. [Ayrıntılı kullanım](README.md) · [Mimari](ARCHITECTURE.md) · [Yol haritası](ROADMAP.md)
