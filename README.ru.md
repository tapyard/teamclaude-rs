# teamrouter-rs

[![crates.io](https://img.shields.io/crates/v/teamrouter-rs.svg)](https://crates.io/crates/teamrouter-rs)
[![CI](https://github.com/tapyard/teamrouter-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/tapyard/teamrouter-rs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

[English](README.md) | Русский

Локальный прокси для [Claude Code](https://claude.ai/claude-code) и [Codex](https://github.com/openai/codex): держит пул ваших
собственных аккаунтов и переходит на следующий, когда квота кончается, так что долгие сессии агентов идут дальше, а не встают на
429.

**Это неофициальный порт на Rust** программы [TeamClaude](https://github.com/KarpelesLab/teamclaude) от KarpelesLab (MIT) и её
[форка DZamataev](https://github.com/DZamataev/teamclaude); он воспроизводит версию 1.1.34. Его делали не авторы TeamClaude, и он
не одобрен ни ими, ни Anthropic, ни OpenAI. Устанавливаемая программа называется `teamrouter`: она читает тот же конфиг,
понимает те же команды и отвечает на тех же адресах, поэтому можно перейти с версии на Node и вернуться.

**До 0.2.0 она называлась `teamclaude-rs`,** команда — `teamclaude`. Оригинал собирается стать TeamRouter, и порт взял это имя
раньше. Всё, что установлено, прописано в скриптах и настроено под старым именем, продолжает работать:
[Переход с teamclaude-rs 0.1.0](#переход-с-teamclaude-rs-010).

**Для одного человека:** вы запускаете много сессий агентов, у вас больше одного своего аккаунта Claude или ChatGPT, и вы не
хотите каждый раз входить в следующий руками. Это не средство [делить аккаунты](#границы-и-условия-использования).

Отличия от оригинала: **нет веб-дашборда** (TUI, `teamrouter status` и MCP на месте), своя нумерация версий, обновления берутся с
crates.io, а не из npm. Все остальные намеренные отличия перечислены в [docs/differences.md](docs/differences.md).

Зачем порт: маленький сервер. Под одинаковой нагрузкой на одном ядре:

| | TeamClaude 1.1.34 (Node 26) | teamrouter-rs |
|---|---:|---:|
| Память сразу после запуска | 88 МБ | 12 МБ |
| Память, пик за весь прогон | 331 МБ | 49 МБ |
| От запуска до первого ответа | 293 мс | 10 мс |
| Короткий запрос, весь ответ (медиана) | 1,7 мс | 0,9 мс |
| 100 потоков сразу, первый байт (медиана) | 72 мс | 4 мс |

Замер 25.12.2026 на Steam Deck, сервер закреплён за одним ядром, провайдер поддельный и на той же машине, шесть поддельных
аккаунтов; медианы трёх прогонов. С настоящим провайдером почти всё время ответа занимает модель, так что ждите разницы в памяти,
а не более быстрых ответов. Все числа, условия и команда для повтора — [docs/benchmarks.md](docs/benchmarks.md).

## Установка

Проверяется Linux, и готовые файлы собираются для него. На macOS программа собирается из исходников, но там её никто не проверял;
Windows не поддерживается.

### Через Cargo

Rust 1.89 или новее и компилятор C:

```bash
cargo install teamrouter-rs --locked
```

С [cargo-binstall](https://github.com/cargo-bins/cargo-binstall), который вместо компиляции берёт готовый файл из релиза GitHub:

```bash
cargo binstall teamrouter-rs
```

Для компиляции нужно больше памяти, чем есть на сервере с 1 ГБ. Там берите готовый файл.

### Готовый файл

В каждом [релизе](https://github.com/tapyard/teamrouter-rs/releases) лежат статические файлы для Linux x86_64 и aarch64, они не
зависят от glibc системы. Ожидаемый SHA-256 каждого архива записан внутри крейта на crates.io, поэтому архив берите с GitHub, а
контрольную сумму — с crates.io:

```bash
version=0.2.0
target=x86_64-unknown-linux-musl      # или aarch64-unknown-linux-musl
name=teamrouter-rs-$version-$target

curl -sSfLO https://github.com/tapyard/teamrouter-rs/releases/download/v$version/$name.tar.gz
curl -sSfL https://static.crates.io/crates/teamrouter-rs/teamrouter-rs-$version.crate \
  | tar -xzO teamrouter-rs-$version/release/binaries.json     # "sha256" вашей платформы
sha256sum $name.tar.gz                                        # должен совпасть

tar -xzf $name.tar.gz
mkdir -p ~/.local/bin && install -m 755 $name/teamrouter ~/.local/bin/teamrouter
```

Файл, положенный вами самими, потом умеет обновлять себя ([Обновление](#обновление)), если и он, и его каталог ваши. Файл,
принадлежащий root, обновляется командой `sudo teamrouter update`.

### Из исходников

```bash
git clone https://github.com/tapyard/teamrouter-rs
cd teamrouter-rs
cargo build --release --locked      # target/release/teamrouter
```

Статический файл для другой машины — [docs/development.md](docs/development.md#building-and-testing).

### Docker

Образ не опубликован: соберите из клона. Монтируйте каталог, а не один файл: сохранение конфига заменяет файл целиком.

```bash
docker build -t teamrouter .
docker run --rm -it -v "$PWD/data:/data" teamrouter login
docker run -d -p 3456:3456 -v "$PWD/data:/data" teamrouter
```

Клиенты снаружи контейнера должны предъявлять `proxy.apiKey` из `data/teamrouter.json`. Подробнее —
[Running in a container](docs/usage.md#running-in-a-container).

### Nix

```bash
nix run github:tapyard/teamrouter-rs -- help
```

В flake есть также модуль NixOS и модуль Home Manager: [nix/README.md](nix/README.md).

## Быстрый старт

Claude Code:

```bash
teamrouter login      # вход через браузер, по разу на аккаунт
teamrouter server     # прокси с TUI
teamrouter run        # в другом терминале: Claude Code через прокси
```

Уже вошли в Claude Code? `teamrouter import` возьмёт этот вход. Собственный вход самому Claude Code всё равно нужен: аккаунты пула
прокси использует в сторону провайдера. По SSH `login` печатает ссылку, которую можно открыть где угодно, и принимает вставленный
код.

Codex (экспериментально):

```bash
teamrouter login --codex      # по разу на аккаунт
teamrouter server
eval "$(teamrouter env)"      # в оболочке, где запускаете Codex
codex
```

Ключи API, сторонние провайдеры, несколько организаций на один адрес и отдельный прокси у аккаунта —
[docs/accounts.md](docs/accounts.md).

## Повседневные команды

```bash
teamrouter accounts            # аккаунты, тариф и состояние токенов
teamrouter status              # квоты вживую, нужен работающий сервер
teamrouter attach              # TUI сервера, работающего в фоне
teamrouter switch <name>       # предпочесть этот аккаунт
teamrouter disable <name>      # вывести аккаунт из ротации (enable вернёт)
teamrouter priority <name> 1   # порядок ротации, меньшее раньше
teamrouter cordon <name>       # не давать ему новых разговоров, идущие закончатся
teamrouter alias --install     # обычный `claude` тоже пойдёт через прокси
teamrouter help                # всё остальное
```

Все команды — [docs/usage.md](docs/usage.md).

## Обновление

```bash
teamrouter update      # поставить новую версию
teamrouter version     # эта версия и версия TeamClaude, которую она воспроизводит
```

Новые версии берутся с crates.io. Что чем обновляется:

| Как установлено | `teamrouter update` | Фоновое `autoUpdate` |
|---|---|---|
| `cargo install teamrouter-rs` | `cargo binstall`, если он есть, иначе `cargo install --locked` с низким приоритетом | то же |
| готовый файл, положенный руками | скачивает, проверяет и заменяет себя; прежний файл остаётся рядом как `teamrouter.previous` | то же, если файл ваш |
| `teamrouter deploy`, Docker, Nix, сборочное дерево | подсказывает, как обновить такую установку | ничего |

Без cargo-binstall обновление установки через Cargo — это компиляция; в фоне она идёт только для сервера, у которого свободно не
меньше 4 ГБ памяти, а в остальных случаях печатается команда.

Фоновая проверка спрашивает не чаще раза в сутки и никогда не работает от root. Работающий сервер не перезапускается: новая версия
действует со следующего запуска. **Чтобы выключить**, задайте `TEAMROUTER_DISABLE_AUTOUPDATE=1` или `"autoUpdate": false` в
конфиге. Подробнее — [docs/usage.md](docs/usage.md#updating).

## Работа службой

```bash
teamrouter service install     # пользовательский unit systemd на Linux, LaunchAgent на macOS
teamrouter service status
```

На сервере, где вы не залогинены, выполните ещё `loginctl enable-linger`. Системная служба и развёртывание из ref Git с проверкой
здоровья и откатом — [docs/deployment.md](docs/deployment.md).

## Переход с teamclaude-rs 0.1.0

Срочно делать ничего не нужно: 0.2.0 — та же программа под новым именем, и **все старые имена продолжают работать**: конфиг
`~/.config/teamclaude.json` и все файлы рядом с ним, переменные `TEAMCLAUDE_*`, адреса `/teamclaude/…`, службы, алиасы и сама команда
`teamclaude`, кроме установки через Cargo (ниже). На диске ничего не переносится и не переименовывается, и 0.1.0 снова запустится на тех же файлах.

| Как была установлена 0.1.0 | Что сделать |
|---|---|
| Готовый файл, положенный руками | Ничего, или `teamclaude update`. Файл заменяется на месте и сохраняет имя; новую команду даёт ссылка `ln -s teamclaude teamrouter` рядом |
| `cargo install teamclaude-rs` | Команды ниже, по порядку; их же печатает `teamclaude update`. Cargo привязывает программу к пакету, поэтому сделать это за вас нельзя |
| Docker | Собрать образ заново. Существующий `/data/teamclaude.json` используется, `docker exec … teamclaude …` работает |
| Nix | `services.teamclaude` работает с предупреждением; переименуйте в `services.teamrouter`, когда удобно. [Подробности](nix/README.md#coming-from-teamclaude-rs-010) |
| `teamclaude deploy` | Развёртывать как раньше. Каталог, unit и команда на том сервере остаются `teamclaude` |

Если вы пользуетесь службой или алиасом оболочки, создайте их один раз заново. Они займут место прежних и сохранят конфиг и то, что вы
добавили вручную:

```bash
teamrouter service install     # остановит teamclaude.service, перенесёт его настройки, запустит teamrouter.service
teamrouter alias --install
```

**При установке через Cargo** важен порядок: до этого служба и алиас запускают старый файл, а `cargo uninstall` его удаляет.

```bash
cargo install teamrouter-rs --locked
teamrouter service install                 # только если есть служба
teamrouter alias --install                 # только если есть алиас
cargo uninstall teamclaude-rs
ln -s teamrouter ~/.cargo/bin/teamclaude   # сохраняет старую команду
```

Последняя строка — для всего, что вызывает `teamclaude` по имени: скрипты, задания cron, а в настройках Claude Code строка состояния
(`teamclaude statusline`) и Stop hook (`teamclaude stop-hook`), которые иначе молча перестанут работать. Вместо ссылки можно написать там
`teamrouter`. Ссылку создавайте после `uninstall`: иначе он её удалит.

После 0.2.0 новых версий `teamclaude-rs` не будет. Что именно делает каждое старое имя —
[docs/usage.md](docs/usage.md#the-old-name).

## Переход с версии на Node

Конфиг, состояние квот, история расхода, сертификаты MITM и журналы остаются на своих местах и подходят обеим версиям. Существующий
`teamclaude.json` используется как есть; конфиг, который создаёт этот порт, называется `teamrouter.json`, и версия на Node его тоже
находит. **Две версии одновременно на одном конфиге не запускайте:** каждая обновляла бы токены сама. Команды CLI одной версии при
работающем сервере другой безопасны: блокировка файла у них общая.

1. Сохраните копию. Конфиг содержит токены, поэтому читать её должны только вы:

   ```bash
   (cd ~/.config && umask 077 && mkdir -p teamclaude-backup && cp -a teamclaude*.* teamclaude-backup/ && ls teamclaude-backup)
   ```

2. Остановите сервер на Node и дождитесь его выхода: при остановке он дописывает обновлённые токены.
3. Поставьте этот порт и запустите.

В зависимости от того, как работала версия на Node:

- **Из npm, запуск вручную.** Её команды тоже называются `teamclaude` и `teamrouter`, поэтому удалите пакет
  (`npm uninstall -g @karpeleslab/teamclaude`) или поставьте новый файл раньше в `PATH`. Проверка: `teamrouter version` печатает
  `teamrouter-rs` во второй строке.
- **Через `teamclaude service`.** Выполните `teamrouter service install`. Команда остановит и заменит `teamclaude.service`, который
  запускал `node`, и сохранит заданный ему конфиг.
- **Своя служба systemd.** Замените в `ExecStart` команду `node …/src/index.js` на путь к программе, например
  `ExecStart=/usr/local/bin/teamrouter server --headless`, затем `systemctl daemon-reload && systemctl restart <ваш unit>`.
- **Через `teamclaude deploy`.** Выполните установку ещё раз новой программой. Она перепишет unit так, что он запускает и релизы
  на Rust, и релизы на Node; прежние релизы остаются.

  ```bash
  sudo TEAMROUTER_DEPLOY_BINARY=/root/teamrouter /root/teamrouter deploy install \
    https://github.com/tapyard/teamrouter-rs.git --ref main --switch-remote
  ```

  `--switch-remote` нужен, потому что репозиторий другой: без него команда откажет и ничего не изменит. При сбое на любом шаге
  возвращается всё прежнее, включая адрес репозитория. Подробности —
  [docs/deployment.md](docs/deployment.md#migrating-from-the-node-version).

После запуска проверьте `teamrouter status` (аккаунты, квоты, версия сервера) и `teamrouter accounts` (срок токенов).

### Откат

1. Остановите сервер и дождитесь выхода. Если выполняли `teamrouter service install`, выполните `teamrouter service uninstall`: другая
   версия этой службы не знает, и у двух служб был бы один конфиг.
2. Запустите другую версию. 0.1.0: верните на место `<программа>.previous` или
   `cargo install teamclaude-rs --version 0.1.0 --locked`, а в конфиге задайте `"autoUpdate": false`, иначе она снова обновится. Версия
   на Node: `npm install -g @karpeleslab/teamclaude` или прежний путь в unit; для развёртывания — `teamclaude deploy rollback`. Затем
   `teamclaude service install`, если служба была.

Конфиг и состояние восстанавливать из копии **не нужно**: порт сохраняет незнакомые поля и пишет файлы в том же виде. Копия — только
на случай повреждённого файла. Токены обновления одноразовые, поэтому старая копия конфига, скорее всего, потребует войти заново.

## Настройка

Файл — `~/.config/teamrouter.json` или уже существующий `teamclaude.json` (учитывается `$XDG_CONFIG_HOME`; другой путь —
`TEAMROUTER_CONFIG`). Все поля и переменные окружения — [docs/configuration.md](docs/configuration.md), пример — [config.example.json](config.example.json).

## Безопасность

- **Что хранится.** Токены аккаунтов и ключи API в конфиге и файлах рядом, читать их можете только вы. Журналы запросов
  выключены, пока вы их не включите, и содержат ваши разговоры.
- **Где слушает.** `127.0.0.1`, порт 3456. Чтобы принимать другие машины, задаётся `proxy.host`, и они должны предъявлять
  `proxy.apiKey` или клиентский ключ. Контейнер слушает все свои интерфейсы.
- **Центр сертификации MITM** создаётся рядом с конфигом, и ему доверяют только процессы, которые вы на него направили. В системное
  хранилище он не добавляется.
- **Подлинные источники этого порта** — крейт [`teamrouter-rs`](https://crates.io/crates/teamrouter-rs) (до 0.2.0 включительно также `teamclaude-rs`) и репозиторий
  [github.com/tapyard/teamrouter-rs](https://github.com/tapyard/teamrouter-rs) с его релизами, и больше ничего. Оригинал
  предупреждает, что TeamClaude (программа на Node) никогда не раздаётся архивом с готовым файлом и что у него есть вредоносные
  копии. Этот порт архивы с файлами выпускает, но только в релизах своего репозитория, с контрольными суммами в крейте
  ([проверить](#готовый-файл)).

Об уязвимостях сообщайте приватно: [SECURITY.md](SECURITY.md).

## Границы и условия использования

Один человек, его собственные аккаунты и клиент самого провайдера: Claude Code для аккаунтов Claude, Codex CLI для аккаунтов
Codex. Это не способ делить подписки между людьми и не мост, по которому другой клиент тратит вход подписки. Подходит ли ваше
использование под условия провайдера, проверяйте сами; понимание сопровождающего, не являющееся юридической консультацией, —
[docs/compliance.md](docs/compliance.md).

## Документация

Страницы документации на английском.

| Страница | О чём |
|---|---|
| [accounts](docs/accounts.md) | вход, импорт, ключи API, организации, Codex, сторонние провайдеры, прокси у аккаунта |
| [usage](docs/usage.md) | сервер, TUI, команды, обновление, MCP, журналы |
| [configuration](docs/configuration.md) | все поля и переменные окружения |
| [routing](docs/routing.md) | выбор аккаунта, маршруты, закрепление, распределение сессий |
| [quota](docs/quota.md) | квоты, прогрев, ожидание сброса |
| [proxy-modes](docs/proxy-modes.md) | режим MITM, исходящие прокси |
| [deployment](docs/deployment.md) | развёртывание из Git, откат |
| [local-ai](docs/local-ai.md), [vscode](docs/vscode.md) | локальные модели; расширение VS Code |
| [compliance](docs/compliance.md) | границы и условия использования |
| [differences](docs/differences.md) | чем отличается от версии на Node |
| [design](docs/design.md), [development](docs/development.md), [benchmarks](docs/benchmarks.md) | как устроено и измерено |

## Разработка

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Программа на Node — спецификация; обе версии гоняются по одним сценариям с поддельным провайдером. См.
[CONTRIBUTING.md](CONTRIBUTING.md) и [docs/development.md](docs/development.md). Изменения по версиям —
[CHANGELOG.md](CHANGELOG.md).

## Лицензия

MIT, см. [LICENSE](LICENSE). Исходная программа — KarpelesLab и участники TeamClaude.

"Claude" и "Claude Code" — товарные знаки Anthropic; "Codex" и "ChatGPT" — товарные знаки OpenAI. Проект не связан с этими
компаниями, не одобрен и не спонсируется ими.
