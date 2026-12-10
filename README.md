# XREAL Bridge

[![GitHub Sponsors](https://img.shields.io/badge/GitHub%20Sponsors-%D0%BE%D1%82%20%245-EA4AAA?labelColor=24292f&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/davnozdu) [![PayPal](https://img.shields.io/badge/PayPal-%D0%BF%D0%BE%D0%B4%D0%B4%D0%B5%D1%80%D0%B6%D0%B0%D1%82%D1%8C%20%D0%BF%D1%80%D0%BE%D0%B5%D0%BA%D1%82-00457C?labelColor=0070ba&logo=paypal&logoColor=white)](https://paypal.me/davnozdu) [![ЮMoney](https://davnozdu.github.io/support/badges/yoomoney.svg)](https://yoomoney.ru/to/41001241988579)

Лёгкий Docker-мост со встроенной **веб-админкой (`/admin`)** для очков XREAL One Pro.
Подключается к официальным нетронутым контейнерам **Torsher** и **Plex**, чтобы их можно было обновлять штатно. (`xreal-youtube` остаётся отдельным сервисом на порту `27200`.)

## Возможности

- **Веб-админка `http://<IP_NAS>:27300/admin`:**
  - живой статус Torsher (доступность, авторизация, наличие индексаторов) и Plex;
  - создание аккаунта владельца в новом Torsher прямо из админки;
  - авторизация в Torsher по логину/паролю или по коду привязки (Device Pairing);
  - быстрые ссылки в панель Torsher и Prowlarr для настройки трекеров/озвучки;
  - настройка прокси Plex, пароля доступа очков (`PASSWORD`) и пароля админки (`ADMIN_PASSWORD`);
  - все параметры сохраняются в `/data/config.json` и применяются сразу без перезапуска Docker;
  - автоматическая генерация готовых конфигов для очков (`torsher.conf`, `plex.conf`).
- **Минимальный размер образа:** чистый Rust-бинарник без `ffmpeg`, `python` и `node` — перекодированием видео (VAAPI/NVENC) занимается сам официальный Torsher.

## Маршруты

| Путь | Назначение |
|---|---|
| `/` → `/admin` | Веб-админка |
| `/health` | Проверка работоспособности |
| `/torsher/...` (или `/p/<PASSWORD>/torsher/...`) | Портал Torsher для `xreal_plex --torsher` |
| `/plex/...` (или `/p/<PASSWORD>/plex/...`) | Обратный прокси для Plex |

## Быстрый старт

1. Поднимите стек из [docker-compose.yml](docker-compose.yml):
   ```bash
   docker compose up -d
   ```
2. Откройте **`http://<IP_NAS>:27300/admin`**:
   - создайте аккаунт владельца Torsher (или войдите в существующий / привяжите по коду);
   - перейдите в панель Torsher / Prowlarr, чтобы добавить нужные трекеры и лимит качества 1080p;
   - при желании укажите адрес Plex и пароль доступа;
   - скопируйте готовый `torsher.conf` в `/usrdata/opt/var/torsher.conf` на очках.

## Поддержать проект

Проект делается в свободное время и бесплатно. Если он сэкономил вам время — можно отблагодарить:

[![GitHub Sponsors](https://img.shields.io/badge/GitHub%20Sponsors-%D0%BE%D1%82%20%245-EA4AAA?labelColor=24292f&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/davnozdu) [![PayPal](https://img.shields.io/badge/PayPal-%D0%BF%D0%BE%D0%B4%D0%B4%D0%B5%D1%80%D0%B6%D0%B0%D1%82%D1%8C%20%D0%BF%D1%80%D0%BE%D0%B5%D0%BA%D1%82-00457C?labelColor=0070ba&logo=paypal&logoColor=white)](https://paypal.me/davnozdu) [![ЮMoney](https://davnozdu.github.io/support/badges/yoomoney.svg)](https://yoomoney.ru/to/41001241988579)

Спонсорство по желанию: код и релизы остаются открытыми для всех.
