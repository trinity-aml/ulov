# Ulov

Агрегатор торрентов с 23 трекеров. Собирает раздачи в свою файловую базу и отдаёт их через
Jackett API, Torznab и простой JSON API: для Lampa, Radarr, Sonarr, Prowlarr.

Ulov — порт [jacred-go](https://github.com/trinity-aml/jacred-go) на Rust, а тот — порт
[jacred](https://github.com/jacred-fdb/jacred). Каталог `Data/`, `init.yaml`, `crontab` и адреса
те же, поэтому [перейти с jacred-go](#переход-с-jacred-go) можно заменой бинарника, а при необходимости
вернуться обратно.

- [Установка](#установка)
- [Переход с jacred-go](#переход-с-jacred-go)
- [Настройка](#настройка)
- [Подключение клиентов](#подключение-клиентов)
- [Обслуживание](#обслуживание)
- [Чего нет](#чего-нет)
- [Сборка](#сборка)

## Установка

Готовые бинарники — на странице [релизов](https://github.com/trinity-aml/ulov/releases). Установка
не нужна, это один файл.

| Система | amd64 | arm64 | 32-битные |
|---|---|---|---|
| Linux (любой дистрибутив) | `ulov-linux-amd64` | `ulov-linux-arm64` | `ulov-linux-386`, `ulov-linux-arm` (ARMv7) |
| Windows 10 и новее | `ulov-windows-amd64.exe` | `ulov-windows-arm64.exe` | `ulov-windows-386.exe` |
| macOS 11 и новее | `ulov-darwin-amd64` | `ulov-darwin-arm64` | |
| FreeBSD | `ulov-freebsd-amd64` | `ulov-freebsd-arm64` | |

Ulov работает в том каталоге, из которого запущен: там лежат `init.yaml`, `crontab` и `Data/`. Для пробы хватит
запустить файл и открыть `http://127.0.0.1:9117/settings`.

**Linux, служба systemd:**

```bash
# в каталоге со скачанными файлами
sudo useradd --system --user-group --home-dir /opt/ulov --create-home ulov
sudo install -m 755 ulov-linux-amd64 /opt/ulov/ulov
sudo install -m 755 flaresolverr-linux-amd64 /opt/ulov/flaresolverr-rust
sudo install -o ulov -g ulov -m 600 init.yaml.example /opt/ulov/init.yaml   # впишите логины трекеров
sudo install -o ulov -g ulov -m 644 crontab /opt/ulov/crontab
sudo install -m 644 ulov.service /etc/systemd/system/
sudo systemctl enable --now ulov
curl http://127.0.0.1:9117/health
```

**macOS** не запускает скачанные программы без подписи, пока их не разрешить:
`xattr -d com.apple.quarantine ulov-darwin-arm64 && chmod +x ulov-darwin-arm64`.

**Браузер.** Трекеры за Cloudflare проходятся через браузер, а им управляет отдельная программа —
[flaresolverr-rust](https://github.com/trinity-aml/flaresolverr-rust/releases) (или
[flaresolverr-go](https://github.com/trinity-aml/flaresolverr-go/releases) 1.1.6 и новее). Её бинарник
кладут рядом с Ulov под именем `flaresolverr-rust` или `flaresolverr-go`; запускает и останавливает её
сам Ulov. Другой путь — в переменной `ULOV_FLARESOLVERR`. Браузер (CloakBrowser, около 700 МБ на диске)
Ulov скачивает сам. На сервере без экрана нужен Xvfb и библиотеки Chromium:

```bash
sudo apt install xvfb fonts-liberation libasound2t64 libgbm1 libgtk-3-0t64 libnss3   # Debian 13, Ubuntu 24.04
sudo apt install xvfb fonts-liberation libasound2 libgbm1 libgtk-3-0 libnss3         # Debian 12, Ubuntu 22.04
```

В Windows и macOS экран уже есть, Xvfb там не нужен, но проход Cloudflare там ещё не проверялся. Без этой программы работает всё, кроме трекеров за
Cloudflare.

**Docker.** В образе уже есть и служба браузера, и Xvfb:

```bash
mkdir data && sudo chown 1000 data
docker compose up -d        # compose.yaml; init.yaml, crontab и Data/ — в ./data
docker compose cp ulov:/usr/share/doc/ulov/crontab data/crontab
```

## Переход с jacred-go

Ниже jacred-go стоит в `/opt/jacred` и работает службой `jacred` от пользователя `jacred`. Каталог, службу и
пользователя можно оставить прежними.

1. Скачайте Ulov и службу браузера, как в [установке](#установка).
2. Остановите старый сервер: `sudo systemctl stop jacred`. Два сервера на одной базе работать не должны,
   а с одной учётной записью — делят её лимиты.
3. Сохраните копию: `sudo cp -a /opt/jacred /opt/jacred.go`.
4. Положите бинарник рядом и проверьте базу, ничего в ней не меняя:
   ```bash
   sudo install -m 755 ulov-linux-amd64 /opt/jacred/ulov
   sudo -u jacred sh -c 'cd /opt/jacred && ./ulov maintain'
   ```
5. Укажите новый бинарник в `ExecStart` (`sudo systemctl edit --full jacred`) и запустите:
   `sudo systemctl start jacred`, затем `journalctl -u jacred -f`.
6. Один раз пересчитайте озвучки старых раздач: `curl http://127.0.0.1:9117/dev/updatedetails`
   (если задан `devkey` — с `?devkey=…`). Сервер при этом работает; база в 600 тысяч файлов заняла 10 минут. Те,
   кто синхронизируется с вашим сервером, скачают изменённые раздачи заново.

`Data/`, `init.yaml`, `crontab`, сохранённые входы и адреса остаются прежними. Чтобы вернуться, верните
старый бинарник: формат базы один.

Что заметно изменится:

- Radarr, Sonarr и Prowlarr теперь принимают Ulov как индексатор и находят фильмы и сериалы по номеру
  IMDb, сезону и серии.
- Озвучки ищутся по словарю, а не подстрокой: «Интерны» больше не дают озвучку «Интер».
- Личные ключи учётных записей (toloka, animelayer, lostfilm) больше не попадают в magnet. Раздачи,
  записанные раньше, сами не исправятся.
- Незнакомый аргумент командной строки — ошибка.
- Если браузер не указан в `init.yaml`, берётся CloakBrowser с окном: другие не проходят проверку rutracker.

## Настройка

Все настройки — в `init.yaml`, пояснения — в [`init.yaml.example`](init.yaml.example). Их же можно менять в
браузере: `http://<адрес>:9117/settings`. Файл перечитывается сам.

Адреса `/admin/*`, `/dev/*`, `/cron/*` и `/jsondb/*` отвечают только локальной сети, поэтому извне страницы
настройки и расписания бесполезны.
`apikey` закрывает поиск, `devkey` — служебные адреса.

**За обратным прокси (nginx, Caddy, туннель) задайте `devkey`:** Ulov видит адрес прокси, а не клиента, и все
запросы считает локальными. Страницы спросят ключи сами, встроенный планировщик их подставит, а заданиям системного
cron их нужно дописать в адрес: `/cron/rutor/parse?apikey=…&devkey=…`.

**Расписание.** Обходы запускаются только по расписанию из файла [`crontab`](crontab). Включите что-то одно:

- `scheduler: true` в `init.yaml` — задания запускает сам Ulov, править их можно на странице `/schedule`;
- системный cron: `sudo crontab -u ulov /opt/ulov/crontab`.

Время — местное (`TZ`).

Состояние трекеров — на странице `/trackers`, в JSON — `/stats/parsers`. Журнал — в stdout
(`journalctl -u ulov`), подробность задаёт `RUST_LOG`, например `RUST_LOG=debug`.

**Дорожки раздач.** `tracks: true` — Ulov сам узнаёт, какие в раздаче озвучки, языки и субтитры: качает по
BitTorrent в память начало самого большого видеофайла и показывает его `ffprobe`. По умолчанию выключено.
Прежде чем включать, учтите:

- это исходящие соединения с участниками раздач с вашего адреса и 1–40 МБ трафика на раздачу; назад ничего
  не раздаётся;
- видео качается только в оперативную память, не больше 32 МБ, на диск оно не пишется; весь анализ вместе с
  `ffprobe` может занять до 150 МБ;
- раздачи проверяются по одной, и большая старая база может занять недели;
- `ffprobe` берётся из PATH, а если его нет — на Linux скачивается в `Data/bin` (42 МБ), в других системах его
  нужно поставить самому;
- на FreeBSD анализа дорожек нет.

## Подключение клиентов

| Клиент | Адрес |
|---|---|
| Radarr, Sonarr (Torznab) | `http://<адрес>:9117`, путь API `/torznab/api` |
| Prowlarr (Generic Torznab) | `http://<адрес>:9117`, путь API `/torznab/api` |
| Lampa и другие (Jackett) | `http://<адрес>:9117` |
| Свои программы | `http://<адрес>:9117/api/v1.0/torrents?search=…` |

Ключ API — `apikey` из `init.yaml`; если он пуст, подойдёт любой. Один трекер вместо всех —
`/api/v2.0/indexers/<трекер>/results/torznab/api`.

В Radarr выберите в профиле качества язык «Any» или «Russian»: с языком по умолчанию («Original») он
отвергает русские раздачи.

Все адреса и параметры описаны в [документации jacred-go](https://github.com/trinity-aml/jacred-go/blob/main/README.ru.md).

## Обслуживание

```bash
cd /opt/ulov                       # там, где init.yaml и Data/
./ulov --version
./ulov maintain                    # какие файлы базы не читаются и есть ли их снимки
./ulov maintain --mode=restore     # восстановить их из снимков; сервер остановить
```

Снимки базы Ulov делает сам, раз в день, в `Data/backup/`. Настройки и входы можно сохранить архивом:
страница `/settings` или `GET /admin/backup?credentials=true`. В таком архиве — логины и куки.

## Чего нет

- Парсера viruseproject и адресов `/debug/*` (профилировщик Go).
- Настроек, которые ничего не меняли: `web`, `log` (общий, не у трекера), `memlimit`, `gcpercent`, `tracksdelay`, `trackscategory`, `tsuri`,
  `flaresolverr`, `reqMinute`, `BypassOnLocal`. Старый `init.yaml` с ними читается, а при сохранении из `/settings`
  они пропадут.
- Анализа дорожек на FreeBSD.

## Сборка

Нужны Rust 1.98 или новее, cmake, clang и perl: BoringSSL собирается из исходников.

```bash
cargo build --release               # target/release/ulov — для этой машины
cargo test
./build-all.sh                      # все платформы в dist/, на Linux x86_64
docker build -t ulov .
```

Для `build-all.sh` нужны ещё cargo-zigbuild, zig, nasm и цели Rust (`./build-all.sh --list`). Версии для macOS
собираются на самой macOS, там хватает cargo, cmake и Xcode.

Лицензия — [GPL-3.0](LICENSE).
