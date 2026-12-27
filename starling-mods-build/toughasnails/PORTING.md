# Tough As Nails → Starling: состояние порта

Этап 1 (контент) собран и проверен `cargo sunrise-mod check` + `build`
(инструмент из `~/workspace/goxel-check/target/debug/cargo-sunrise-mod`):
`target/sunrise-mod/toughasnails.smod` (14 КБ, 56 файлов).

Формат в этом форке не `.hmod`, а `.smod` + `sunrise-mod.toml`
(docs/modding/src/concepts/how-mods-work.md).

## Как устроен пакет

- `sunrise-mod.toml`: id `toughasnails`, side `both`, `[[jar]]` ссылка на
  оригинальный jar (id/version/sha512). Ассеты и data оригинала НЕ копируются
  в пакет (лицензия All Rights Reserved; docs прямо запрещают копировать
  распакованный jar) — игра читает их как пассивный слой из
  `<game home>/jars/<sha512>.jar`. Оригинал надо положить туда вручную,
  игра сама jar не скачивает.
- Собственные декларации: `data/toughasnails/sunrise/` —
  4 блока, 44 предмета, 6 mob-эффектов, 1 креативная вкладка.
  Шаблоны ванильные (напитки от `minecraft:potion`, фляги от
  `minecraft:glass_bottle`, броня от кожаной), свойства приблизительные.

## Что уже работает данными (через jar-слой + декларации)

Модели, текстуры, 18 языков, blockstates, рецепты vanilla-типов
(20 shaped, 7 shapeless, 4 smithing, 8 dye, 10 brewing), лут-таблицы
блоков, теги, damage types (hyperthermia/thirst), зачарования
(thermal_tuning, water_cleansing — как data), адвансменты рецептов.

## Что НЕ работает без Rust-кода (этап 2, native-мод)

- Жажда и температура: состояние игрока (attachments), тик-логика
  (entity/level tick hooks), HUD-шкалы (`register_gui_layers` +
  DrawContext), синхронизация клиент↔сервер (payloads; в оригинале
  UpdateThirst/UpdateTemperature/DrinkInWorld пакеты).
- Питьё из мира/фляг, грязная вода и отравление, эффекты перегрева и
  обморожения как поведение (декларации эффектов без тик-логики),
  уменьшенное здоровье.
- Блоки с block entity и меню: water_purifier (свой тип рецепта
  `toughasnails:water_purifying`, 14 рецептов — без кода тип неизвестен),
  thermoregulator, temperature_gauge, rain_collector (наполнение дождём).
- Профессия жителя climatologist, POI, структуры деревень, трейд-сеты:
  data есть, регистрации профессии/POI в контент-формате нет — нужен код.

Оценка этапа 2: ядро (жажда+температура+HUD+питьё) — порядка 2-4 тыс.
строк Rust; блоки с меню и житель — ещё столько же.

## Блокеры и честные ограничения

- Сезоны — это отдельный мод Serene Seasons, в этом jar его нет
  (зависимости только fabric-api и glitchcore >=26.3.0.0.3). Портировать
  сезоны — отдельный проект, и без изменения генерации/биомов в самом
  Starling полноценно не выйдет.
- Сервер без мода: side=both, join handshake Sunrise откажет клиенту с
  модом на сервере без него (и наоборот). На обычном ванильном/Paper
  сервере 26.3 этот мод не заработает вообще — там нет ни блоков, ни
  жажды; это не чинится клиентским модом.
- В игре пакет не запускался: check/build прошли, живой тест нужен
  с подготовленными ресурсами Starling и jar в game home.

## Команды

```sh
export SUNRISE_HOME=<scratch>   # jar положить в $SUNRISE_HOME/jars/<sha512>.jar
cd ~/workspace/starling-mods/tough-as-nails/port
~/workspace/goxel-check/target/debug/cargo-sunrise-mod sunrise-mod check
~/workspace/goxel-check/target/debug/cargo-sunrise-mod sunrise-mod build
```

## Этап 2 (native, 2026-12-27)

Написано в `src/logic.rs` (чистые правила + юнит-тесты) и `src/lib.rs`
(хуки mod API):

- Жажда 0..20 + скрытая гидратация + exhaustion (как голод): пассивный
  расход, быстрее в жаре/Незере и при нагрузке; урон `toughasnails:thirst`
  при нуле, не чаще раза в секунду.
- Температура тела -12..+12, дрейф к целевому уровню окружения
  (биом, высота, Незер/Энд, heating/cooling блоки, шерстяная/листовая
  броня, вода/дождь, нагрузка — сэмплинг в хуке пока измерение+высота,
  остальные поля Environment готовы к подключению). Урон
  `toughasnails:hyperthermia` при >=+10, `minecraft:freeze` при <=-10.
- Питьё: таблица напитков из hydration/poison_chance тегов оригинала
  (соки, бутылки, фляги по материалам с ёмкостью, грязная вода с шансом
  отравления), хук `living_entity_use_item_finish`; питьё из мира —
  логика и канал `toughasnails:drink_world` готовы, триггер (клик по воде
  пустой рукой/флягой) не подключён.
- HUD: слой `toughasnails:survival` — полоса жажды + индикатор
  температуры; клиент принимает синк `toughasnails:state` (кодек в
  logic::sync), в одиночной игре состояние общее.
- Блоки: state-машины water_purifier (грязная+топливо->очищенная, 10 c),
  thermoregulator (топливо нагрева/охлаждения, радиус 8, +-4),
  rain_collector (дождь+открытое небо) написаны и протестированы;
  block-entity/menu Part wiring и свой тип рецепта purifier НЕ подключены —
  в игре блоки пока декоративные с меню-пустышками этапа 1.
- Состояние игрока: карта по entity id; intended home — attachment
  `toughasnails:survival` с serialize+sync кодеками (не зарегистрировано).

Сборка: `cargo test --offline` против локального sunrise-mod-api из
goxel-check (SDK с nightly на этой VM не фетчится: nightly без sdk.json).
`cargo sunrise-mod build` нужен на машине с SDK/пином под билд Starling
пользователя; нативный мод компилируется под точный билд игры.

Совместимость: на обычном Forge/Fabric/NeoForge сервере с TAN этот клиент
не заработает как модовый: сервер ждёт свой модовый handshake и регистрацию
контента GlitchCore/TAN, Starling говорит ванильным протоколом 26.3 +
Sunrise payload negotiation. Ванильный/Paper сервер пустит как обычного
игрока без жажды/блоков; Forge/Fabric с обязательными модами — нет.
Рабочий мультиплеер: Sunrise/Starling сервер с этим же .smod у обоих.
