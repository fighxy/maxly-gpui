# maxly-gpui

Неофициальный клиент [MAX](https://max.ru) для Windows и Linux (в том числе Arch). Переписка идёт с `api2.oneme.ru` по протоколу десктопного клиента, телеметрия не отправляется. Окно рисует GPUI.

Сессия представляется сборкой MAX Desktop для Windows 26.41.0.83760 — так её видит сервер, и на Linux тоже. Вход и база остаются на этом компьютере: база зашифрована SQLCipher. Ключ базы и токен входа лежат в Диспетчере учётных данных Windows или, на Linux, в Secret Service (gnome-keyring или KWallet). Для входа лучше отдельный тестовый аккаунт.

Клиент в работе. Уже есть вход по QR и по номеру, список чатов, поиск по чатам, каналам и сообщениям (включая поиск внутри открытого чата или канала), текст, пересылка, фото, видео и файлы, реакции, анимированные эмодзи, папки и локальный архив чатов. В настройках оформления можно выбрать шрифт (системный, Golos Text, PT Sans или PT Serif) и плавно менять его размер ползунком. Загруженные фото, видео, голосовые и последние сообщения кэшируются на диске: чаты открываются сразу, а последние переписки видны без сети; размер кэша ограничен, старые файлы вытесняются по давности использования. Звонков и большей части экранов официального клиента ещё нет. Карта функций — `rust/MAP.md`.

## Скачать

Готовые сборки для Windows и Linux — в [Releases](https://github.com/fighxy/maxly-gpui/releases). Для Windows это установщик `maxly-gpui-…-setup.exe` (ставится в папку пользователя, создаёт ярлыки) или zip с `maxly-gpui.exe` и `ffmpeg.exe`, для Linux — tar.gz с бинарником, `ffmpeg`, `.desktop` и иконкой.

## Диагностика

Клиент пишет локальный журнал в `logs` рядом с профилем (`%LOCALAPPDATA%\maxly-gpui\logs` на Windows, `$XDG_DATA_HOME/maxly-gpui/logs` на Linux): семь дневных файлов, сеть, экраны, медленные кадры и паники. Уровень меняется через `MAXLY_LOG=debug` или `--log-level=debug`; папку открывает «Настройки → Данные → Открыть журнал». В журнал не попадают текст сообщений, имена, номера, токены и пути URL — только идентификаторы, опкоды, размеры и время. Отдельный `--trace` по-прежнему пишет локальную трассировку протокола с собственной очисткой данных. Наружу не отправляется ничего.

## Стек

- Rust 1.100, edition 2024
- Интерфейс: [GPUI](https://github.com/zed-industries/zed) и [gpui-kit](https://github.com/longbridge/gpui-kit) 1.0.0 (официальный GPUI 0.3.0). Ядро крутится на своём runtime Tokio
- Протокол: кадры с 10-байтным заголовком, MessagePack, сжатие LZ4
- TLS: rustls. Хосты `*.oneme.ru` доверяют приложенному Russian Trusted Root CA либо корню Mozilla
- Загрузка и скачивание файлов: HTTP через reqwest
- Хранение: SQLCipher (SQLite), локальный кэш медиа на диске и связка ключей системы (Credential Manager или Secret Service)
- Шрифты: системный, встроенные Golos Text, PT Sans и PT Serif (SIL OFL 1.1)

## Крейты

| Крейт | Зачем |
|---|---|
| `maxly-gpui` | Окно и экраны |
| `max-core` | Сессия, вход, чаты, сообщения, медиа |
| `max-proto` | Кадры, опкоды, пакеты |
| `max-transport` | TLS-соединение, ping, ответы по `seq` |
| `max-identity` | Идентификатор устройства, user agent, таблица версии |
| `max-store` | Зашифрованная база, кэш медиа и секреты ОС |
| `max-lottie` | Анимированные эмодзи через ThorVG |

## Библиотеки

Версии — прямые зависимости.

Интерфейс: `gpui-kit` 1.0.0 (официальный GPUI 0.3.0), `image` 0.25.9, `qrcode` 0.15.0, `tray-icon` 0.26.1 (на Linux через StatusNotifier, без `libappindicator`), `winsafe` 0.0.29 (только Windows), `jiff` 1.0.1, `dirs` 7.0.0, `rodio` 0.23.0 (голосовые), отдельный LGPL FFmpeg (видео).

Протокол и данные: `lz4_flex` 0.14.2, `rmpv` 1.3.1, `serde` 1.0, `serde_json` 1.0, `serde_bytes` 0.11.19, `bytes` 1.12.2.

Сеть: `tokio` 1.54.1, `tokio-util` 0.7.20, `rustls` 0.23.46, `tokio-rustls` 0.26.6, `webpki-roots` 1.0.12, `reqwest` 0.13.

Хранение и секреты: `rusqlite` 0.40.2 со сборкой `bundled-sqlcipher-vendored-openssl`, `sha2` 0.10.9 (имена файлов кэша), `keyring` 3.6.3 (`windows-native` и `sync-secret-service`), `getrandom` 0.4.3, `zeroize` 1.9.2.

Устройство: `base64` 0.23.1, `iana-time-zone` 0.1.65, `sys-locale` 0.3.2, `winreg` 0.56.0 (только Windows).

Анимация: `thorvg` 0.6.

Шрифты: Golos Text, PT Sans и PT Serif распространяются по SIL Open Font License 1.1, встроены в бинарник; тексты лицензий лежат в `crates/app/assets/fonts/OFL-*.txt` и кладутся рядом с программой в релизных сборках.

Служебные: `thiserror` 2.0.21, `tracing` 0.1.44, `tracing-subscriber` 0.3.23, `tracing-appender` 0.2.5.

## Запуск

Сборка описана в `BUILDING.md`: на Windows нужен Rust MSVC и Perl для OpenSSL внутри SQLCipher, на Arch — `rust`, `perl`, `pkgconf`, `dbus` и связка ключей. Пакет для Arch лежит в `packaging/arch`.

```sh
cargo run -p maxly-gpui -- --demo        # выдуманные данные, без сети
cargo run -p maxly-gpui                  # api2.oneme.ru
```
