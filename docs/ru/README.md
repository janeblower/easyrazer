<p align="center"><img src="../../logo.svg" width="192" alt=""></p>

<h1 align="center">EasyRazer</h1>

<p align="center">
  Лёгкая замена Razer Synapse для аналоговых клавиатур Razer на Windows.
</p>

<p align="center">
  <a href="https://github.com/janeblower/easyrazer/releases/latest"><img src="https://img.shields.io/github/v/release/janeblower/easyrazer" alt="Release"></a>
  <a href="https://github.com/janeblower/easyrazer/actions/workflows/release.yml"><img src="https://github.com/janeblower/easyrazer/actions/workflows/release.yml/badge.svg" alt="Build"></a>
  <a href="https://github.com/janeblower/easyrazer/releases"><img src="https://img.shields.io/github/downloads/janeblower/easyrazer/total" alt="Downloads"></a>
  <img src="https://img.shields.io/badge/platform-Windows-0078D6" alt="Windows">
  <a href="../../LICENSE"><img src="https://img.shields.io/github/license/janeblower/easyrazer" alt="License"></a>
</p>

<p align="center">
  <a href="https://github.com/janeblower/easyrazer/releases/latest/download/EasyRazer-setup-x64.exe"><b>Скачать</b></a> ·
  <a href="https://github.com/janeblower/easyrazer/releases/latest/download/EasyRazer-setup-arm64.exe">ARM64</a> ·
  <a href="usage.md">Руководство</a> ·
  <a href="../../README.md">English</a>
</p>

![Вкладка «Клавиши»: точки нажатия и Rapid Trigger](../screenshots/actuation.png)

> [!NOTE]
> Неофициальный проект, не связан с Razer Inc.

## Зачем

- **Маленький.** Окно на 9 МБ и лёгкие служба с помощником в трее, ~31 МБ памяти в трее. Synapse 4 —
  ~1.2 ГБ на диске, 13 процессов и ~1.75 ГБ памяти.
- **Настройки живут в клавиатуре.** Точки нажатия и профили записываются в её память и
  работают без какого-либо запущенного софта.
- **Печатает прошивка, а не хост.** По умолчанию нажатия определяет сама клавиатура;
  хост подключается только там, где прошивка не умеет, — например, ради Rapid Trigger на
  V2 Analog.
- **Без сети.** Ни аккаунта, ни интернета, ни телеметрии.

Полное сравнение и обоснование: [как это устроено](how-it-works.md).

## Что умеет

**Точка нажатия**
- по каждой клавише: «Применить» — до переподключения, «Записать» — в память клавиатуры;
- Rapid Trigger по клавишам, с раздельной чувствительностью нажатия и отпускания;
- Snap Tap: группы клавиш любого размера, правило для каждой, переключение Fn+LShift.

**Клавиши**
- назначения: другая клавиша с модификаторами, кнопки мыши, медиа, отключение;
- макросы: клавиши, мышь, паузы, запись нажатий;
- слой Hypershift: действие и глубина срабатывания для каждого сочетания с Fn.

**Профили**
- сколько угодно в программе, до пяти — в памяти клавиатуры; Fn+Menu — следующий.

**Подсветка**
- встроенные эффекты с живым предпросмотром;
- своя раскладка цветов по клавишам и зонам;
- переключатель динамического освещения Windows.

**Система**
- работает из трея, запускается с Windows;
- возвращает настройки после переподключения, сна и выхода из Synapse;
- русский и английский интерфейс.

Подробно, с нюансами: [руководство пользователя](usage.md).

Экспериментально: [аналоговый геймпад через hidshim](gamepad.md).

## Поддерживаемые клавиатуры

| Модель | Статус |
|---|---|
| Huntsman V2 Analog (`1532:0266`) | ✅ полная поддержка |
| Huntsman Mini Analog (`1532:0282`) | 🧪 как V2 Analog, без макросов; на железе не проверено |

<details>
<summary>В разработке, на железе не проверено</summary>

| Модель | VID:PID |
|---|---|
| Huntsman V3 Pro | `1532:02A6`, 8 kHz `1532:02CF` |
| Huntsman V3 Pro TKL | `1532:02A7`, 8 kHz `1532:02D0` |
| Huntsman V3 Pro Mini | `1532:02B0` |
| Huntsman V3 TKL 8KHz | `1532:02E5` |
| Huntsman Signature Edition | `1532:02D8` |
| Huntsman V3 Pro Low-profile TKL 8KHz | `1532:02E6` |

</details>

Возможности по моделям и оговорки — в [полной таблице](supported.md). Есть одна из
непроверенных моделей? Отчёты очень пригодятся.

## Установка

1. Скачайте [`EasyRazer-setup-x64.exe`](https://github.com/janeblower/easyrazer/releases/latest/download/EasyRazer-setup-x64.exe)
   из последнего релиза (`EasyRazer-setup-arm64.exe` для Windows on ARM; его драйверы
   экспериментальные, на железе ещё не проверены).
2. Полностью закройте Synapse, включая значок в трее.
3. Запустите установщик и один раз подтвердите запрос администратора Windows. Он положит
   EasyRazer в `Program Files\EasyRazer`, настроит службу EasyRazer, установит драйверы
   [hidshim](https://github.com/janeblower/hidshim) (виртуальные клавиатура и геймпад) и
   запустит службу. Открывайте EasyRazer из меню «Пуск».

Служба ведёт клавиатуру с запуска Windows, без открытого окна; окно и значок в трее — лишь
её лицо. Чтобы обновиться, запустите новый установщик поверх старой версии; чтобы удалить —
«Параметры», «Приложения»: он спросит, удалять ли и настройки. Настройки лежат в
`%ProgramData%\EasyRazer` и общие для всех пользователей ПК. Переход с прежней переносной
`EasyRazer.exe`: сначала закройте её из трея, затем установите; первое окно предложит
перенести её настройки.

На Windows on ARM окну нужен OpenGL, он ставится пакетом
[OpenCL, OpenGL и Vulkan Compatibility Pack](https://apps.microsoft.com/detail/9nqpsl29bfff)
из Microsoft Store. Без него EasyRazer при запуске скажет об этом и предложит ссылку.

Ночные сборки из `master` выходят пре-релизом
[`nightly`](https://github.com/janeblower/easyrazer/releases/tag/nightly).

## Частые вопросы

**Нужно ли удалять Synapse?**
Нет, но запускать их одновременно нельзя: Synapse держит клавиатуру в своём режиме и
перезаписывает настройки. Пока он запущен, EasyRazer ничего не пишет и возвращает
клавиатуру в HW.

**Должен ли EasyRazer всё время работать?**
Точки нажатия и профили, сохранённые кнопкой «Записать», живут в клавиатуре. Rapid
Trigger, Snap Tap и свою раскладку цветов считает программа, им она нужна запущенной.

**Не износится ли клавиатура?**
Изменения идут в оперативную память клавиатуры; во flash программа пишет только по явной
команде «Записать» и только изменённые клавиши. Перед первой записью за сессию — бэкап в
`%ProgramData%\EasyRazer`. Подробнее: [износ flash](how-it-works.md#износ-flash).

**Почему Rapid Trigger не работает в окнах администратора и на экране блокировки?**
Windows не пропускает туда ввод от обычных программ, поэтому, пока такое окно в фокусе,
EasyRazer отдаёт ввод прошивке. У линейки V2 Analog аппаратного Rapid Trigger нет; у
линейки V3 он там продолжает работать. Подробнее:
[окна администратора](how-it-works.md#окна-администратора-экран-блокировки-uac).

**Почему в HW диапазон точки нажатия уже?**
На линейке V2 Analog прошивка ограничивает его 1.62–3.56 мм; весь диапазон 1.5–3.6 мм —
только в режиме «Драйвер». У линейки V3 такого ограничения нет: 0.1–4.0 мм в обоих режимах.

## Сборка

Нужны Rust (MSVC) и MSVC Build Tools с Windows SDK.

```
cargo build -p easyrazer-service -p easyrazer-tray -p easyrazer-ui   # отладочная сборка
cargo build --release -p easyrazer-ui -p easyrazer-tray              # target\release\easyrazer.exe, easyrazer-tray.exe
```

Релизный `easyrazer-service.exe` собирается с `--features drivers`: он встраивает драйверы
hidshim, а `HIDSHIM_DRIVER_DIR` должна указывать на распакованный `hidshim-drivers.zip`
(`hidshim-drivers-arm64.zip` для ARM64) того тега hidshim, что в `crates/backend/Cargo.toml`.
Установщик собирает из трёх exe [Inno Setup 6](https://jrsoftware.org/isinfo.php):
`iscc /DArch=x64 /DSrc=<каталог с exe и LICENSES.txt> installer\easyrazer.iss`.

Разработка без установщика: в консоли от администратора
`cargo run -p easyrazer-service -- --console`, в другой консоли с переменной
`EASYRAZER_SERVICE=console` — `cargo run -p easyrazer-ui` (только отладочная сборка). Окно
говорит тогда с этой консольной службой, а не с установленной. Виртуальная клавиатура hidshim
в этом режиме недоступна: занять её может только служба от SYSTEM, клавиши идут через
`SendInput`. Драйверный путь проверяйте на установленной службе.

Сторонние лицензии в окне «О программе» показывает только сборка, сделанная с ними:
установите cargo-about (`cargo install cargo-about --locked --features cli`), выполните
`cargo run -p easyrazer-licenses -- LICENSES.txt` и соберите с переменной
`EASYRAZER_LICENSES`, указывающей на этот файл.

Тесты: `cargo test --workspace`.
Тест на реальной клавиатуре (Synapse закрыт): `cargo test -p easyrazer-backend -- --ignored`.

## Документация

- [Руководство пользователя](usage.md) — функции, управление, ограничения.
- [Как это устроено](how-it-works.md) — сравнение с Synapse, режимы, износ flash.
- [Ctrl+Alt+Del в режиме «Драйвер»](ctrl-alt-del.md) — почему не работает и какие варианты изучались.
- [Разработка](development.md) — структура, правила, новая модель клавиатуры.
- [Модели клавиатур](devices/README.md) — протокол и прошивка каждой поддерживаемой или изученной модели.

## Дорожная карта

- [ ] Анимации подсветки с хоста
- [ ] Нормальный редактор макросов (нынешний рабочий, но черновой)
- [ ] Игровой режим
- [ ] Эмуляция геймпада — маловероятно; нужна — [создайте issue](https://github.com/janeblower/easyrazer/issues)
- [ ] Проверенная на железе поддержка других моделей
- [ ] Linux

Что уже вышло: [релизы](https://github.com/janeblower/easyrazer/releases).

## Лицензия

[GPL-3.0-or-later](../../LICENSE).

Razer и Huntsman — товарные знаки Razer Inc. Проект не связан с Razer Inc., не одобрен
и не спонсируется ею.
