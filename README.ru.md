# teamclaude-rs

[![crates.io](https://img.shields.io/crates/v/teamclaude-rs.svg)](https://crates.io/crates/teamclaude-rs)
[![CI](https://github.com/tapyard/teamclaude-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/tapyard/teamclaude-rs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

[English](README.md) | Русский

Локальный прокси для [Claude Code](https://claude.ai/claude-code) и [Codex](https://github.com/openai/codex): держит пул ваших
собственных аккаунтов и переходит на следующий, когда квота кончается, так что долгие сессии агентов идут дальше, а не встают на
429.

**Это неофициальный порт на Rust** программы [TeamClaude](https://github.com/KarpelesLab/teamclaude) от KarpelesLab (MIT) и её
[форка DZamataev](https://github.com/DZamataev/teamclaude); он воспроизводит версию 1.1.34. Его делали не авторы TeamClaude, и он
не одобрен ни ими, ни Anthropic, ни OpenAI. Устанавливаемая программа называется `teamclaude`: она читает тот же конфиг,
понимает те же команды и отвечает на тех же адресах, поэтому можно перейти с версии на Node и вернуться.

**Для одного человека:** вы запускаете много сессий агентов, у вас больше одного своего аккаунта Claude или ChatGPT, и вы не
хотите каждый раз входить в следующий руками. Это не средство [делить аккаунты](#границы-и-условия-использования).

Отличия от оригинала: **нет веб-дашборда** (TUI, `teamclaude status` и MCP на месте), своя нумерация версий, обновления берутся с
crates.io, а не из npm. Все остальные намеренные отличия перечислены в [docs/differences.md](docs/differences.md).

Зачем порт: маленький сервер. Под одинаковой нагрузкой на одном ядре:

| | TeamClaude 1.1.34 (Node 26) | teamclaude-rs |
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
cargo install teamclaude-rs --locked
```

С [cargo-binstall](https://github.com/cargo-bins/cargo-binstall), который вместо компиляции берёт готовый файл из релиза GitHub:

```bash
cargo binstall teamclaude-rs
```

Для компиляции нужно больше памяти, чем есть на сервере с 1 ГБ. Там берите готовый файл.

### Готовый файл

В каждом [релизе](https://github.com/tapyard/teamclaude-rs/releases) лежат статические файлы для Linux x86_64 и aarch64, они не
зависят от glibc системы. Ожидаемый SHA-256 каждого архива записан внутри крейта на crates.io, поэтому архив берите с GitHub, а
контрольную сумму — с crates.io:

```bash
version=0.1.0
target=x86_64-unknown-linux-musl      # или aarch64-unknown-linux-musl
name=teamclaude-rs-$version-$target

curl -sSfLO https://github.com/tapyard/teamclaude-rs/releases/download/v$version/$name.tar.gz
curl -sSfL https://static.crates.io/crates/teamclaude-rs/teamclaude-rs-$version.crate \
  | tar -xzO teamclaude-rs-$version/release/binaries.json     # "sha256" вашей платформы
sha256sum $name.tar.gz                                        # должен совпасть

tar -xzf $name.tar.gz
mkdir -p ~/.local/bin && install -m 755 $name/teamclaude ~/.local/bin/teamclaude
```

Файл, положенный вами самими, потом умеет обновлять себя ([Обновление](#обновление)), если и он, и его каталог ваши. Файл,
принадлежащий root, обновляется командой `sudo teamclaude update`.

### Из исходников

```bash
git clone https://github.com/tapyard/teamclaude-rs
cd teamclaude-rs
cargo build --release --locked      # target/release/teamclaude
```

Статический файл для другой машины — [docs/development.md](docs/development.md#building-and-testing).

### Docker

Образ не опубликован: соберите из клона. Монтируйте каталог, а не один файл: сохранение конфига заменяет файл целиком.

```bash
docker build -t teamclaude .
docker run --rm -it -v "$PWD/data:/data" teamclaude login
docker run -d -p 3456:3456 -v "$PWD/data:/data" teamclaude
```

Клиенты снаружи контейнера должны предъявлять `proxy.apiKey` из `data/teamclaude.json`. Подробнее —
[Running in a container](docs/usage.md#running-in-a-container).

### Nix

```bash
nix run github:tapyard/teamclaude-rs -- help
```

В flake есть также модуль NixOS и модуль Home Manager: [nix/README.md](nix/README.md).

## Быстрый старт

Claude Code:

```bash
teamclaude login      # вход через браузер, по разу на аккаунт
teamclaude server     # прокси с TUI
teamclaude run        # в другом терминале: Claude Code через прокси
```

Уже вошли в Claude Code? `teamclaude import` возьмёт этот вход. Собственный вход самому Claude Code всё равно нужен: аккаунты пула
прокси использует в сторону провайдера. По SSH `login` печатает ссылку, которую можно открыть где угодно, и принимает вставленный
код.

Codex (экспериментально):

```bash
teamclaude login --codex      # по разу на аккаунт
teamclaude server
eval "$(teamclaude env)"      # в оболочке, где запускаете Codex
codex
```

Ключи API, сторонние провайдеры, несколько организаций на один адрес и отдельный прокси у аккаунта —
[docs/accounts.md](docs/accounts.md).

## Повседневные команды

```bash
teamclaude accounts            # аккаунты, тариф и состояние токенов
teamclaude status              # квоты вживую, нужен работающий сервер
teamclaude attach              # TUI сервера, работающего в фоне
teamclaude switch <name>       # предпочесть этот аккаунт
teamclaude disable <name>      # вывести аккаунт из ротации (enable вернёт)
teamclaude priority <name> 1   # порядок ротации, меньшее раньше
teamclaude cordon <name>       # не давать ему новых разговоров, идущие закончатся
teamclaude alias --install     # обычный `claude` тоже пойдёт через прокси
teamclaude help                # всё остальное
```

Все команды — [docs/usage.md](docs/usage.md).

## Обновление

```bash
teamclaude update      # поставить новую версию
teamclaude version     # эта версия и версия TeamClaude, которую она воспроизводит
```

Новые версии берутся с crates.io. Что чем обновляется:

| Как установлено | `teamclaude update` | Фоновое `autoUpdate` |
|---|---|---|
| `cargo install teamclaude-rs` | `cargo binstall`, если он есть, иначе `cargo install --locked` с низким приоритетом | то же |
| готовый файл, положенный руками | скачивает, проверяет и заменяет себя; прежний файл остаётся рядом как `teamclaude.previous` | то же, если файл ваш |
| `teamclaude deploy`, Docker, Nix, сборочное дерево | подсказывает, как обновить такую установку | ничего |

Без cargo-binstall обновление установки через Cargo — это компиляция; в фоне она идёт только для сервера, у которого свободно не
меньше 4 ГБ памяти, а в остальных случаях печатается команда.

Фоновая проверка спрашивает не чаще раза в сутки и никогда не работает от root. Работающий сервер не перезапускается: новая версия
действует со следующего запуска. **Чтобы выключить**, задайте `TEAMCLAUDE_DISABLE_AUTOUPDATE=1` или `"autoUpdate": false` в
конфиге. Подробнее — [docs/usage.md](docs/usage.md#updating).

## Работа службой

```bash
teamclaude service install     # пользовательский unit systemd на Linux, LaunchAgent на macOS
teamclaude service status
```

На сервере, где вы не залогинены, выполните ещё `loginctl enable-linger`. Системная служба и развёртывание из ref Git с проверкой
здоровья и откатом — [docs/deployment.md](docs/deployment.md).

## Переход с версии на Node

Конфиг, состояние квот, история расхода, сертификаты MITM и журналы остаются на своих местах и подходят обеим версиям. **Две версии
одновременно на одном конфиге не запускайте:** каждая обновляла бы токены сама. Команды CLI одной версии при работающем сервере
другой безопасны: блокировка файла у них общая.

1. Сохраните копию. Конфиг содержит токены, поэтому читать её должны только вы:

   ```bash
   (cd ~/.config && umask 077 && mkdir -p teamclaude-backup && cp -a teamclaude*.* teamclaude-backup/ && ls teamclaude-backup)
   ```

2. Остановите сервер на Node и дождитесь его выхода: при остановке он дописывает обновлённые токены.
3. Поставьте этот порт и запустите.

В зависимости от того, как работала версия на Node:

- **Из npm, запуск вручную.** Удалите пакет (`npm uninstall -g @karpeleslab/teamclaude`) или поставьте новый файл раньше в `PATH`.
  Проверка: `teamclaude help` не упоминает `dashboard`.
- **Через `teamclaude service`.** После замены программы выполните `teamclaude service install` ещё раз, чтобы unit запускал
  программу, а не `node`.
- **Своя служба systemd.** Замените в `ExecStart` команду `node …/src/index.js` на путь к программе, например
  `ExecStart=/usr/local/bin/teamclaude server --headless`, затем `systemctl daemon-reload && systemctl restart teamclaude`.
- **Через `teamclaude deploy`.** Выполните установку ещё раз новой программой. Она перепишет unit так, что он запускает и релизы
  на Rust, и релизы на Node; прежние релизы остаются.

  ```bash
  sudo TEAMCLAUDE_DEPLOY_BINARY=/root/teamclaude /root/teamclaude deploy install \
    https://github.com/tapyard/teamclaude-rs.git --ref main --switch-remote
  ```

  `--switch-remote` нужен, потому что репозиторий другой: без него команда откажет и ничего не изменит. При сбое на любом шаге
  возвращается всё прежнее, включая адрес репозитория. Подробности —
  [docs/deployment.md](docs/deployment.md#migrating-from-the-node-version).

После запуска проверьте `teamclaude status` (аккаунты, квоты, версия сервера) и `teamclaude accounts` (срок токенов).

### Откат

1. Остановите сервер и дождитесь выхода.
2. Верните запуск Node: `npm install -g @karpeleslab/teamclaude` или прежний путь в unit; для развёртывания —
   `teamclaude deploy rollback`.

Конфиг и состояние восстанавливать из копии **не нужно**: порт сохраняет незнакомые поля и пишет файлы в том же виде. Копия — только
на случай повреждённого файла. Токены обновления одноразовые, поэтому старая копия конфига, скорее всего, потребует войти заново.

## Настройка

Файл — `~/.config/teamclaude.json` (учитывается `$XDG_CONFIG_HOME`; другой путь — `TEAMCLAUDE_CONFIG`). Все поля и переменные
окружения — [docs/configuration.md](docs/configuration.md), пример — [config.example.json](config.example.json).

## Безопасность

- **Что хранится.** Токены аккаунтов и ключи API в `teamclaude.json` и файлах рядом, читать их можете только вы. Журналы запросов
  выключены, пока вы их не включите, и содержат ваши разговоры.
- **Где слушает.** `127.0.0.1`, порт 3456. Чтобы принимать другие машины, задаётся `proxy.host`, и они должны предъявлять
  `proxy.apiKey` или клиентский ключ. Контейнер слушает все свои интерфейсы.
- **Центр сертификации MITM** создаётся рядом с конфигом, и ему доверяют только процессы, которые вы на него направили. В системное
  хранилище он не добавляется.
- **Подлинные источники этого порта** — крейт [`teamclaude-rs`](https://crates.io/crates/teamclaude-rs) и репозиторий
  [github.com/tapyard/teamclaude-rs](https://github.com/tapyard/teamclaude-rs) с его релизами, и больше ничего. Оригинал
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

## Переименование в TeamRouter

Оригинал постепенно переименовывает TeamClaude в TeamRouter. Новое имя принимается и здесь: переменные `TEAMROUTER_*` (важнее
`TEAMCLAUDE_*`), адреса `/teamrouter/…`, файл `~/.config/teamrouter.json`, если он есть, и `teamrouter` как второе имя команды
(`ln -s teamclaude teamrouter`). Основными остаются старые имена.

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
