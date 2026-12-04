# trueup (Türkçe özet)

trueup iki veritabanını satır satır karşılaştırır. Veritabanları farklı
motorlarda olabilir (PostgreSQL, SQLite, MySQL 8.4 ve MariaDB 11.4). MySQL ve
MariaDB'de InnoDB tabloları desteklenir. Bulduğu farkı kapatmak için gözden geçirilebilir, geri alınabilir ve
eşzamanlı değişikliklerin üzerine yazmayı reddeden bir senkronizasyon planı
üretir.

- **Açık eşitlik tanımı:** `1` ile `1.00`'ın, `TRUE` ile `1`'in eşit sayılıp
  sayılmayacağını adı konmuş bir profil belirler. Profil rapora ve plana
  yazılır.
- **FK sırası:** Ekleme ve güncellemeler önce ebeveyn tablolarda, silmeler
  önce çocuk tablolarda çalışır. Kendine referans veren tablolarda (ör.
  `employee.manager_id`) satırlar da kendi aralarında sıralanır.
- **Koruma:** Her UPDATE ve DELETE, satırın eski haline bağlıdır ve tam bir
  satırı etkilemek zorundadır. Hedef diff'ten sonra değiştiyse işlemin
  tamamı geri alınır.
- **Geri alma:** `trueup plan inverse` hedefin önceki halini birebir geri
  getirir.

Ayrıntılar için [README.md](README.md) ve [ARCHITECTURE.md](ARCHITECTURE.md).
