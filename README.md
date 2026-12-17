# Akcie na kolu
Spustenie: `docker build -t kola . && docker run -d -p 8080:8080 --restart unless-stopped kola`
Alebo bez Dockeru: `cargo run --release` a otvor http://localhost:8080
Na mobile: otvor adresu v prehliadači -> "Pridať na plochu" (PWA). Pre inštaláciu mimo localhost treba HTTPS.
Zdroje a CSS selektory sú v `sources.json` (netreba prekompilovať, stačí reštart).
