# Повторный аудит Askane 0.10.2-fix

## Область проверки

Локальный исходный код lexer/parser/compiler/bytecode/VM/value, стандартные модули,
Win32 FFI, CLI, зависимости и текстовый поиск возможных секретов. Внешних Rust
зависимостей нет. Проверка не является доказательством отсутствия уязвимостей.
Git CLI недоступен в PATH, поэтому история коммитов и ранее удалённые секреты
не проверялись. Поиск в текущих rs/toml/md/ask/lock не обнаружил явных ключей или
паролей; это эвристика, не полноценный secret scanner.

## Исправления

1. **Высокий: импорт без расширения.** `.ask` добавлялся после проверки пути.
   Теперь расширение добавляется до canonicalize и проверки границ.
2. **Высокий: раскрытие данных через сеть/аргументы.** В sandbox блокируются HTTP,
   sys.args, sys.exit и mem. Окружение уже блокировалось. `mem` требует одновременно
   trusted VM и переменную opt-in; удалён обход защиты через cfg(test).
3. **Высокий: переполнение нативного стека.** Добавлены проверки унарной рекурсии,
   присваиваний, else-if и длинных цепочек AST; ограничена глубина импортов.
4. **Высокий: внедрение HTTP заголовков.** Проверяется строковый Content-Type,
   имена dictionary headers допускают только HTTP token characters.
5. **Средний: сетевые утечки/зависание.** Отключены redirect и автоматическая
   аутентификация Windows; добавлены таймауты, пределы запросов, проверки URL.
   Ошибка запроса больше не содержит полный URL с потенциальными токенами.
6. **Средний: исчерпание ресурсов.** Бюджет VM, bounded file reads, регулярные
   файлы, глубина форматирования/JSON, размер JSON-вывода между узлами.
7. **Средний: обрезание bytecode индексов.** Переполнение таблиц констант,
   upvalue lists и locals ведёт к ошибке компиляции; литералы коллекций ограничены.
8. **Средний: несовместимый JSON.** Запрещены ведущие нули, пустые дроби/экспоненты,
   non-finite числа и неэкранированные управляющие символы.
9. **Средний: Win32 gfx.** Уточнён layout MSG (lPrivate), снят RefCell borrow перед
   DestroyWindow, чтобы синхронный callback не вызвал panic через FFI. Числовые
   аргументы ограничены для предотвращения overflow и чрезмерно длинных линий.
10. **Средний: Windows пути.** Отклоняются device names, ADS и неоднозначные
    завершающие точки/пробелы. Добавлены ignore-правила распространённых secret files.

## Остаточные ограничения

- canonicalize + open — TOCTOU: другой процесс может заменить путь между операциями.
  Hard links позволяют обращаться к содержимому того же файла под другим именем.
  Файловая политика не является полноценной ОС-песочницей.
- Разрешены чтение/запись всех файлов внутри корня: не помещать рядом со скриптом
  личные данные. Сеть в trusted mode может обращаться к локальным/частным адресам.
- Нет общего учёта heap. Циклические Rc-графы не освобождаются; повторные конкатенации,
  крупные коллекции и глубокие значения могут исчерпать память или стек при Drop.
  Бюджет инструкций не ограничивает стоимость одной native-функции и весь wall time.
- Некоторые unchecked stack accesses VM полагаются на корректность компилятора;
  verifier bytecode и масштабный subprocess fuzzing ещё нужны.
- JSON с одиночными surrogate всё ещё заменяется U+FFFD; duplicate keys принимаются.
- GUI запускает дочерний процесс, но его остановка и доставка сообщений требуют
  ручного Windows-тестирования; отказоустойчивый Job Object и полное закрытие pipe
  остаются задачами следующего этапа.
- HTTP ошибки чтения/статуса ещё могут давать частичный ответ; таймауты — на операции,
  не общий deadline. Полноценная поддержка IPv6 URL пока отсутствует.
- mem trusted mode по-прежнему использует числовые handles и умеет запись памяти.
- GUI lifecycle проверен по коду; интерактивные окна и живые HTTPS-серверы не запускались.
- Публикуемый бинарник может содержать build paths/debug metadata. Для релизов нужны
  отдельная сборочная среда, remap-path-prefix, проверка артефактов и подпись.

## Регрессии

Добавлены проверки рекурсивного синтаксиса/AST-цепочек, восстановления VM с захваченными
locals после ошибки, instruction budget, блокировки private API, строгого JSON,
глубины сериализации, Windows special paths, HTTP injection и запрета сети.
Результаты запуска проверок приведены в итоговом сообщении аудита.

## Изменения и аудит 0.11.0 – 0.13.0

1. **Гранулярные права (0.11.0, 0.13.0):** добавлены раздельные флаги `--allow-net[=hosts]`,
   `--allow-read[=dirs]`, `--allow-write[=dirs]`, `--allow-env[=vars]`, `--allow-args`,
   `--allow-clipboard`, `--max-steps=N` и `--timeout=MS`. Импорты наследуют права VM.
2. **Обработка ошибок (0.11.0):** добавлен `try / catch / throw` с раскруткой стека и
   закрытием upvalues; превышение лимита инструкций песочницы не перехватывается.
3. **Укрепление GUI и clipboard (0.12.0, 0.13.0):**
   - временные файлы GUI создаются атомарно с уникальным именем (`create_new`) и удаляются;
   - аргументы Windows квотируются, флаги GUI проходят строгий allowlist;
   - дочерний процесс GUI привязывается к Windows Job Object (fail-closed при ошибке);
   - в `clipboard` добавлена проверка `GlobalSize` и лимит 8 MiB на чтение и запись.
4. **VM, verifier и секреты (0.13.0):**
   - добавлен предзапусковый `verify_proto` (проверка границ констант, локальных слотов,
     upvalues, jump-адресов и замыканий);
   - добавлен wall-clock deadline (30 секунд по умолчанию в песочнице);
   - в `log` добавлено маскирование секретов (`Bearer`, `token=`, `secret=`, `password=`, `api_key=`);
   - в `random.crypto_int` устранён modulo bias с помощью rejection sampling;
   - `cargo test` после правок 0.13.0: 30/30 passed.

### Что остаётся открытым (после 0.13.0)
- Файловая песочница по-прежнему является in-process политикой (TOCTOU, hard links).
- Интерактивное GUI, Job Object и реальный clipboard требуют ручной проверки на Windows.
- Замена числовых handles в `mem` на непрозрачные дескрипторы с `Drop` остаётся в плане.

## Изменения и аудит 0.14.0 – 0.14.2

1. **Исправление смещения локальных слотов и верификатора байткода (`compiler.rs`, `bytecode.rs`):**
   - в `compiler.rs` добавлен учёт `temp_depth` (`stack_height()`), чтобы `Expr::ListComp`, `Expr::Block`, `Expr::Match` и `Expr::TryCatch` внутри составных выражений не затирали временные операнды на стеке VM;
   - `Compiler::local_count` теперь учитывает локальные переменные, захваченные только через `UpvalueDesc` (`is_local: true`);
   - внутренние переменные циклов и `match` переименованы с префиксом `$` (`$for_iter`, `$match_subject`, `$comp_iter` и др.), недоступным из пользовательского синтаксиса;
   - в `verify_proto` добавлена проверка соответствия длины `upvalue_lists` и границ индексов `UpvalueDesc`.
2. **Устранение zombie-фреймов в `VM::call_value` и перехвата лимитов песочницы (`vm.rs`, `test.rs`):**
   - `VM::call_value` теперь корректно раскручивает `frames`, `stack`, `open_upvalues` и `try_handlers` при ошибке внутри вызываемого замыкания (ранее при вызове через `test.assert_err` код после ошибки мог продолжить выполнение);
   - фатальные ошибки песочницы (`Sandbox instruction limit exceeded` и `Execution timeout`) больше не могут быть перехвачены или подавлены через `try / catch` или `test.assert_err`, в том числе внутри `map`/`filter`/`reduce` и `process.run()`.
3. **Защита файловой песочницы от UNC/SMB-утечек, оракула существования файлов и дропа бинарников (`vm.rs`, `fs.rs`):**
   - заблокированы UNC-пути (`\\server\share`, `//server/share`), пространства имён устройств (`\\.\`, `\\?\`), `CLOCK$` и drive-relative пути (`C:file`), что предотвращает исходящие SMB-обращения и утечку NTLMv2-хешей в режиме песочницы;
   - добавлена лексическая проверка принадлежности пути к `sandbox_root` / `allow_read` / `allow_write` до обращения к файловой системе, устраняющая оракул проверки существования внешних файлов и папок по тексту ошибки ОС;
   - в `fs.write` и `fs.append` добавлены проверка симлинков, лимит 32 MiB и запрет записи исполняемых/скриптовых расширений (`.exe`, `.dll`, `.bat`, `.cmd`, `.ps1`, `.vbs`, `.msi` и др.) в режиме песочницы;
   - исправлена каноникализация многоуровневых новых путей для `fs.mkdir("a/b/c")`.
4. **Изоляция `process.run()`, учёт `--timeout` в `sleep`/`http`/`dialog` и защита от DoS (`process.rs`, `sys.rs`, `time.rs`, `glob.rs`, `strings.rs`, `regex.rs`, `gfx.rs`, `dialog.rs`, `main.rs`):**
   - `process.run()` на Windows изолирует дочерние процессы через Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), проверяет `--timeout` (даже с `--unsafe`) и запрещает обход `--allow-exec=cmd` через относительные пути с разделителями;
   - `sys.sleep` и `time.sleep_ms` ограничены остатком времени `--timeout`;
   - в `glob.match` устранён экспоненциальный backtracking $O(2^N)$ и снято искусственное ограничение глубины 64 символа на длину пути;
   - добавлены лимиты размера результата для конкатенации строк (64 MiB), списков (`10_000_000` элементов), `strings.replace`, `strings.join`, `regex.replace`, а также лимиты объектов `gfx` (`IMAGES`, `texts`) и флаг `OFN_NOCHANGEDIR` в файловых диалогах;
   - `askane permissions` теперь рекурсивно обходит всё AST (включая вложенные блоки и функции), учитывает `process`, `dialog`, `audio` и транзитивно проверяет локальные импорты `.ask`;
   - `cargo test` после правок 0.14.2: 36/36 passed.

## Изменения и аудит 0.14.3

1. **Таймауты, CLI и пути песочницы (`vm.rs`, `main.rs`, `fs.rs`):**
   - в `VM::execute` введён независимый `step_counter`, чтобы `--timeout` срабатывал даже при `--unsafe` (`max_instructions == None`); в CLI явные `--timeout` и `--max-steps` больше не затираются порядком флага `--unsafe`;
   - относительные `--allow-read` / `--allow-write` резолвятся относительно стартового CWD CLI и поддерживают ещё не созданные каталоги через каноникализацию существующего предка; в `normalize_lexical` учтены Windows-префиксы `\\?\` и регистронезависимость;
   - `askane permissions` ограничивает глубину импортов (`depth < 32`), а не общее число файлов `visited`, и не подавляет ошибки импортируемых `.ask` файлов; `collect_ask_files` пропускает симлинки и отслеживает посещённые директории;
   - `fs.copy()` ограничен регулярными файлами и лимитом `MAX_FS_BYTES` (32 MiB); `fs.remove()` и `fs.move()` работают с самим симлинком внутри песочницы без удаления/перемещения его цели; `fs.glob()` корректно проверяет пути при вызове из подкаталога модуля.
2. **Процессы, GUI Studio и графика (`process.rs`, `gui.rs`, `gfx.rs`):**
   - `process.run()` ожидает потоки чтения `stdout`/`stderr` с периодической проверкой `vm.check_timeout()` и принудительно завершает `ProcessJob` / группу процессов `-pgid`, если потомок оставил фоновый процесс с открытыми пайпами;
   - в `gui.rs` устранена гонка закрытия `child_job` / `child_stdin` в фоновом потоке, добавлен `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` для Job Object и очистка временного файла на всех путях ошибки;
   - `gfx` очищает кэш `IMAGES` и `LAST_FRAME` в `gfx.close()` и при `Drop` у `VM`.
3. **VM, компилятор, парсер и стандартная библиотека (`compiler.rs`, `parser.rs`, `bytecode.rs`, `value.rs`, `glob.rs`, `regex.rs`, `math.rs`, `datetime.rs`):**
   - исправлена рекурсия локальных и модульных функций (`Stmt::FnDecl` при `scope_depth > 0`), добавлена проверка числового типа в `Pattern::Range` и однократное вычисление объекта/индекса при составном присваивании;
   - устранены паники переполнения в `Op::Slice`, `math.abs(i64::MIN)` и `datetime.parse_iso` (плюс проверка валидности дней месяца);
   - ограничена работа на DAG-графах в `Value::equals_depth` (мемоизация + бюджет) и `Value::fmt_with_seen`, а в `unique`/`sort`/`flatten`/`map`/`filter`/`reduce`/`any`/`all`/`find` добавлен `vm.check_timeout()`;
   - `glob.match` переписан на итеративный DP с корректной границей сегмента `**/`; в `regex` счётчик backtracking привязан к стартовой позиции, добавлена проверка таймаута, экранирование в `[...]` и ошибка при превышении лимита замен в `regex.replace`;
   - `verify_proto_depth` проверяет `Op::MakeModule` и запрещает `Constant::Function` в `Op::Constant`; `format_askane_source` и `needs_more_input` корректно обрабатывают `"""..."""`, `r"..."` и `/* ... */`.
   - `cargo test --locked` после правок 0.14.3: 37/37 passed.

## Реализованные меры безопасности и стабилизации (0.15.0)
1. **Единый бюджет ресурсов `ResourceBudget` (`vm.rs`, `modules/*`, `main.rs`, `gui.rs`):**
   - аллокации (`bytes`, строки, списки, словари, множества, структуры), I/O-байты и стоимость тяжёлых нативных операций (`strings.repeat`/`replace`/`join`, `base64`, `hex`, `hash`, `fs`, `random`) проверяются через `charge_alloc` / `charge_io` / `charge_work` с поддержкой `--max-mem=MB`;
   - ошибки исчерпания бюджета памяти/I/O помечены как unrecoverable в `is_unrecoverable_error`, чтобы `try`/`catch` и `test.assert_err` не могли их подавить.
2. **Изоляция `askane.toml` и многофайловых модулей (`main.rs`, `vm.rs`, `compiler.rs`):**
   - `askane.toml` является строго декларативным (`entry`, `tests`, `[limits]`): любые поля/секции вроде `[permissions]`, `allow_*`, `sandbox = false` или `unsafe` игнорируются и никогда не выдают привилегий песочницы; пути `entry` и `tests` проверяются на отсутствие абсолютных путей и выхода `..` за корень проекта (`resolve_manifest_subpath`);
   - относительные импорты внутри модулей разрешаются относительно `Closure.base_dir` самого импортирующего модуля и строго проверяются на границы `sandbox_root` (`resolve_read_path_from`); `askane permissions` отслеживает транзитивные импорты `from ... import` и пакеты директорий `mod.ask`.
3. **Безопасность новых конструкций и оптимизаций VM (`value.rs`, `bytecode.rs`, `parser.rs`, `vm.rs`, `main.rs`):**
   - `SetKey::from_value` отклоняет `NaN` и не-хешируемые мутабельные типы, сохраняет консистентность `Int`/`Float` и нормализует `-0.0`;
   - inline-кэши глобальных переменных и полей структур привязаны к монотонному `ic_epoch` (`self.frames.is_empty()`), что исключает коллизии при переиспользовании адресов `Rc<FunctionProto>`;
   - `Op::ForPrep`/`Op::ForIter` делают снимок при итерации по `set` и проверяют актуальную длину списка на каждой итерации; `verify_proto_depth` валидирует `Constant::Struct`, `kw_lists`, `JumpIfArgPresent`, `ForPrep`/`ForIter`; `askane fmt` проверяет синтаксис через `Lexer` и `Parser` до и после форматирования.
   - `cargo test --locked` после правок 0.15.0: 41/41 passed.

## Исправления безопасности и стабильности (0.16.1)

1. **Песочница, раскрутка стека и лимиты VM (`vm.rs`, `compiler.rs`, `bytecode.rs`, `value.rs`, `lexer.rs`, `parser.rs`):**
   - `attenuate_permissions`: пустые списки `[]` для `read`, `write`, `net`, `env`, `exec` теперь задают полный запрет (`None` и ограничение корней `restrict_*_to_explicit_roots = true`) вместо wildcard `Some(vec![])`; раздельное отслеживание `restrict_read_to_explicit_roots` и `restrict_write_to_explicit_roots` и запрет эскалации через `read: true` / `write: true` после сужения;
   - `unwind_cleanups_scope`: при выбросе ошибки из `defer` или `with.close()` раскрутка останавливается на `active_try_cleanup_len` текущего фрейма, поэтому внешние `CleanupKind::Sandbox` и `defer` выше границы `try` не снимаются до перехода на `catch_ip`, а ошибки от `defer` выше `try.cleanup_len` не перехватываются внутренним `catch`;
   - `Value::equals_depth` / `equals_vm`: коиндуктивный `visiting` + мемоизация без предковой зависимости, общий бюджет работы и периодическая проверка `charge_work` / таймаута защищают от экспоненциального взрыва на DAG;
   - тегированные шаблоны `log"..."` / `sql"..."` больше не падают при наличии локального `import log` / `import sql`, корректно вызывая встроенный обработчик когда биндинг указывает на `Value::Module`;
   - учёт аллокаций/работы добавлен в `SetIndex`, `SetAttr`, `ForPrep` (`str`/`set`), `str()`, `keys()`, `values()`, `entries()`, `sort()`, `reverse()`, `set()`, `chars()`, `bytes.to_list()`, `to_utf8()`; синхронизируется `frame.ip` перед вызовами конструкторов/замыканий; в парсере/лексере/верификаторе байткода исправлены проверка `verify_proto` (`depth == 0 && upvalue_count != 0`, `is_variadic && arity == 0`, `param_names`), обход плейсхолдера `_`, `looks_like_control_block`, точный парсинг суффиксов длительности и hex `\xHH` в байтовых строках.
2. **Стандартная библиотека и модули (`html.rs`, `xml.rs`, `collections.rs`, `binary.rs`, `diff.rs`, `pprint.rs`, `toml.rs`, `ui.rs`, `gfx.rs`, `input.rs`, `archive.rs`, `compress.rs`, `fs.rs`, `os.rs`, `log.rs`, `cli.rs`, `strings.rs`, `regex.rs`, `random.rs`, `hex.rs`):**
   - устранены бесконечный цикл в `html.parse` / `xml.parse` при незакрытом `<` и циклические/глубокие рекурсии без таймаута и учёта аллокаций;
   - устранены паники/OOM и целочисленные переполнения в `ui.slider` (`min > max`), `ui.inject_resize` / `WM_SIZE` (ограничение до 4096 + `charge_alloc`), `binary.pack/unpack`, `collections.window` / `PriorityQueue` (`try_borrow` и `checked_add`), `diff`, `pprint`, `toml.parse/stringify`, `compress` (`inflate_zlib`, `inflate_raw`, `gzip_decompress`), `strings.slice`, `regex`, `random.shuffle`, `cli.parse` и `hex.decode`;
   - усилена проверка архивов в `archive.extract()` / `create()` (запрет `:`, симлинков и исполняемых расширений через `check_safe_write_target`), скрытие реального пути в `os.cwd()` при песочнице и расширенное редактирование секретов в `log`.
3. **CLI, манифесты и инструменты (`main.rs`):**
   - при `!perms.allow_all` лимиты из `askane.toml` (`max_steps`, `max_mem_mb`, `timeout_ms`) ограничиваются сверху значениями `Permissions::sandboxed()`; пути манифеста и `askane.toml` проверяются на симлинки и выход за `canon_root`;
   - `askane check` компилирует блоки `spec`; `askane permissions` рекурсивно учитывает `needs` и приоритет `pkg/mod.ask` перед `pkg.ask`; `askane fmt` и REPL сохраняют `b"..."` и многострочные строковые литералы.
   - `cargo test --locked`: 52/52 passed.


## Red-team аудит и укрепление безопасности (0.20.1)

1. **Файловая песочница, VFS, бандлер и кэш (`vm.rs`, `modules/fs.rs`, `modules/kv.rs`, `modules/archive.rs`, `bundle.rs`, `bytecode.rs`, `scene/cache.rs`, `main.rs`):**
   - добавлена сквозная проверка `is_symlink_or_reparse_point` (включая Windows `FILE_ATTRIBUTE_REPARSE_POINT` `0x0400`) во всех обходах ФС, бандлере, кэшах `.askc`/`ASKAS` и `kv.compact()`;
   - закрыт доступ песочницы на чтение, запись, удаление и обход `__askcache__`, а также запись скриптов/артефактов `.ask`, `.askc`, `.askas`, `.askpak` и dotfiles в `check_safe_write_target`;
   - временные файлы кэшей и `kv.compact()` создаются атомарно (`create_new(true)`) со случайным суффиксом без fallback `fs::write`;
   - режим `BundleMode::Hermetic` централизован в `resolve_read_path`/`resolve_read_path_from`, чтение архивов/кэшей медиа переведено на `vfs_read_bytes`; заблокированы смешанные ведущие слэши `/\`, `\/` и пробелы перед точкой в именах устройств Windows (`CON .txt`);
   - в `run_pak_archive` применяются явные CLI-лимиты; в `append_csv`/`append_csv_paths` отклоняются пустые значения allowlist.
2. **Изоляция VM, верификатор байткода и green-tasks (`vm.rs`, `value.rs`, `compiler.rs`, `bytecode.rs`, `modules/test.rs`):**
   - внутренние вызовы `__check_needs`, `__close_resource`, `__sleep_checked` заменены на выделенные опкоды `Op::CheckNeeds`, `Op::CloseResource`, `Op::SleepChecked`, недоступные для подмены из пользовательских глобальных переменных;
   - замыкания захватывают и пересекают политику `sandbox(...)` (`Closure.captured_policy`), а `Op::TailCall` сохраняет политику текущего фрейма на время хвостового вызова; запрещена мутация внутренних полей `__*` через `SetAttr`;
   - в `verify_proto_depth` добавлен абстрактный анализ высоты стека, глубины `try`, инициализации локальных слотов и терминаторов;
   - итеративный `Drop for Value` защищает нативный стек от переполнения на глубоко вложенных графах без изменения 16-байтного layout `Value`;
   - исправлена сохранность разделяемых upvalues при переключении green-tasks (`task.yield_now()`) и введены непредсказуемые ID дескрипторов/задач/каналов.
3. **Сеть, TLS, процессы, криптография и системный FFI (`modules/http.rs`, `platform/linux_tls.rs`, `modules/net.rs`, `modules/ws.rs`, `modules/process.rs`, `modules/crypto.rs`, `modules/hash.rs`, `modules/log.rs`, `modules/random.rs`, `gui.rs`, `audio_backend.rs`, `modules/mem.rs`, `platform/dl.rs`):**
   - перед установлением соединений везде выполняется `VM::resolve_and_validate_addr` с блокировкой loopback, RFC1918, link-local (`169.254.0.0/16`, `fe80::/10`), ULA, CGNAT, multicast и IPv4-mapped IPv6 (кроме явного IP в `--allow-net` или `--unsafe`);
   - в `http` запрещены framing/routing заголовки и управляющие символы, включена политика TLS 1.2+ в WinHTTP и валидация каждого hop при редиректах в Linux OpenSSL HAL с проверкой IP SAN;
   - в `process.run()` на Windows устранён перехват `.bat`/`.cmd` из CWD (`resolve_windows_command` ищет `.exe` только по абсолютным каталогам `PATH` вне `sandbox_root`) и привязка к Job Object выполняется через `CREATE_SUSPENDED` до запуска потока;
   - системные DLL загружаются с `LOAD_LIBRARY_SEARCH_SYSTEM32`; в `gui.rs`, `gfx.rs`, `ui.rs` добавлены `catch_unwind` и безопасный `RefCell::try_borrow`; устранены raw-pointer утечки/гонки в `gui.rs`, `audio_backend.rs` и `mem.rs` (непрозрачная таблица дескрипторов с `Drop`);
   - устранены паники и OOM-бомбы без предварительного списания бюджета в медиакодеках, парсерах `toml`/`json`/`csv`/`lsp`, `scene`/`gltf`/`tiled`/`terrain`/`cubemap` и `buffer`.


## Укрепление безопасности и OS-изоляция (0.21.0)

1. **OS-песочница и дескрипторная проверка ФС (`platform/os_sandbox.rs`, `platform/os_fs.rs`, `modules/fs.rs`, `modules/http.rs`):**
   - добавлен флаг `--os-sandbox`, запускающий скрипт в дочернем изолированном воркере: на Windows с Restricted Token уровня Low Integrity (`S-1-16-4096`) и вложенным Job Object (`KILL_ON_JOB_CLOSE`), на Linux с `PR_SET_NO_NEW_PRIVS` и ресурсными `RLIMIT_*`;
   - открытые файловые дескрипторы проверяются после открытия на отсутствие подмены симлинками и NTFS reparse-points (`os_fs.rs`), снижая TOCTOU-окно;
   - в Windows WinHTTP отключены системные прокси (`WINHTTP_ACCESS_TYPE_NO_PROXY`), добавлено предварительное разрешение адресов через `getaddrinfo` с SSRF-валидацией на каждом hop редиректа и привязкой сокета к провалидированному IP (DNS rebinding pinning).
2. **Безопасность новых парсеров и декодеров (`raster.rs`, `font_ttf.rs`, `media/audio/{flac,mp3,ogg,compressed}.rs`):**
   - модули программного 3D-растеризатора (`raster`) и TrueType-рендерера (`font_ttf`) скомпилированы под `#![forbid(unsafe_code)]`; декодеры сжатого аудио (`FLAC`, `MP3`, `Ogg Vorbis`) не используют `unsafe`;
   - TrueType-парсер не исполняет и пропускает хинтинг-байткод (`fpgm`, `prep`, `cvt `, инструкции `glyf`), ограничивает вложенность составных глифов (`depth <= 8`), размер файла (`16 MiB`) и аллокации в `BudgetCore`;
   - сжатые аудиоформаты требуют явного opt-in `audio.load(src, #{ compressed: true })`, запрещены под `--deterministic` (`E_AUDIO_NONDET`) и покрыты fuzz-тестами на нулевые Rust-паники.
