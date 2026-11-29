# Terms of Use, Acceptable Use & Legal Disclaimer (Askane)

Last updated: 2026-11-29

## 1. Relationship to the MIT License

All Askane source code and official binaries are distributed under the [MIT License](LICENSE). Nothing in this document narrows, revokes, or restricts the permissions granted by the MIT License. This page sets out intended-use boundaries, security disclaimers, privacy expectations, and voluntary sponsorship terms for the Askane runtime (`askane` CLI, bytecode VM, `ASKANE-PAK` bundler, LSP server, and Askane Studio v2).

## 2. General-Purpose Software & Authorized Use

Askane is a general-purpose scripting language, compiler, bytecode virtual machine, and 2D/media application runtime written in Rust.

- **Authorized Systems Only:** Privileged features including `--unsafe`, `ASKANE_ENABLE_UNSAFE_MEM=1` (`mem` module), subprocess execution (`process.run`), desktop automation/clipboard (`input`, `clipboard`), raw memory/byte manipulation, and network modules (`net`, `http`, `ws`) are provided strictly for local software development, debugging, research, automation, and testing on hardware, software, and processes that you own or have explicit legal authorization from the owner to inspect or interact with.
- **Prohibited Uses:** You must not use Askane to build, distribute, or operate malware, perform unauthorized computer access or process memory tampering, circumvent access controls or authentication without permission, conduct denial-of-service attacks, scrape or probe private networks unlawfully, or violate any applicable local, national, or international law.
- **No Endorsement of Third-Party Scripts or Bundles:** Askane can execute `.ask` source scripts, `.askc` bytecode caches, and `ASKANE-PAK` bundles created by third parties. The author (`askane-co`) does not review, endorse, guarantee, or assume responsibility for any third-party script, library, game, or `.pak`/`.exe` bundle created with Askane.
- **Sole User Responsibility:** The person or organization writing, compiling, bundling, or running code with Askane bears sole technical and legal responsibility for that code and all outcomes of executing it.

## 3. Sandbox Scope, Verification & Security Boundaries

Askane implements a default-deny capability model at the VM layer (constraining filesystem paths to the sandbox root and blocking network, multi-channel audio, env vars, CLI args, clipboard, global input, subprocesses, and `mem` unless explicitly permitted via flags or `sandbox { ... }` attenuation).

However, **runtime sandboxing is an in-process policy, not an OS-level security boundary**:

- **Not a VM / Container Replacement:** Askane does not replace hardware virtualization, OS containers, AppContainers, kernel namespaces, or restricted OS user accounts. Never run untrusted or adversarial scripts/bundles directly on machines containing sensitive credentials or critical data without OS-level isolation.
- **Explicit Override Risks:** Passing `--unsafe`, `ASKANE_ENABLE_UNSAFE_MEM=1`, or broad flags (`--allow-read`, `--allow-write`, `--allow-exec`, `--allow-net`) intentionally lowers VM barriers at your own risk.
- **Bundle Hashing vs Code Signing:** `askane bundle` (`ASKANE-PAK`) verifies payload integrity using SHA-256 hashes to detect corruption or tampering, which is **not** a cryptographic identity signature or trusted certificate authority verification. Do not treat a valid SHA-256 hash as proof that a third-party bundle comes from a trusted author.
- See [SECURITY.md](SECURITY.md) and [SECURITY_AUDIT.md](SECURITY_AUDIT.md) for detailed threat-model coverage.

## 4. Zero Telemetry, Local Artifacts & Privacy

Askane runs entirely locally on your device:

- **No Telemetry or Remote Reporting:** Neither the `askane` CLI, VM runtime, LSP server, nor Askane Studio v2 collects, stores, or transmits telemetry, usage metrics, crash reports, source code, or personal data to `askane-co` or any third-party analytics server.
- **Local Files & Cache:** When executed locally, Askane may read or write local files only as explicitly invoked by CLI commands or permitted scripts (such as `__askcache__/*.askc` bytecode caches, test snapshots, user-opened `kv` stores, or explicit Windows Studio setup settings).
- **Network Activity:** Outbound/inbound network traffic happens only when explicitly performed by user scripts via `http`, `net`, or `ws` under configured permission flags.
- **External Platforms:** Interactions, payments, accounts, and personal data on GitHub, DonationAlerts (`https://dalink.to/askane`), Boosty, or other hosting/payment providers are governed solely by those platforms' own terms of service and privacy policies. `askane-co` does not operate an independent payment database or collect donor personal data directly.

## 5. Voluntary Donations, Sponsorship & No Obligations

- **Unconditional Voluntary Gifts (`https://dalink.to/askane`):** Any money sent through DonationAlerts is a strictly voluntary, unconditional gift to support the author's open-source maintenance and development efforts.
- **No Goods, Services, or SLA:** Voluntary donations do **not** establish a contract, employment, consulting agreement, service-level agreement (SLA), commercial license upgrade, custom feature commitment, priority bug-fix guarantee, or decision/governance rights over Askane.
- **No Refunds:** Donations are non-refundable except where required by mandatory applicable law or the payment platform's own user agreement.
- **Separate Subscription Platforms (e.g., Boosty, if ever used):** If paid subscription tiers, digital goods, or consulting services are ever offered separately on another platform, those transactions are strictly limited to what is explicitly described on that platform and are governed by that platform's public offer and applicable tax and consumer laws.

## 6. Legal Compliance, "AS IS" Disclaimer & Limitation of Liability

You are responsible for ensuring that your use, modification, bundling, and redistribution of Askane comply with all applicable laws (including cybersecurity, computer-misuse, privacy, export control, and consumer regulations in your jurisdiction).

THE SOFTWARE, TOOLS, DOCUMENTATION, AND PREBUILT BINARIES ARE PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE, NON-INFRINGEMENT, UNINTERRUPTED OPERATION, OR SECURITY ISOLATION. TO THE MAXIMUM EXTENT PERMITTED BY APPLICABLE LAW, THE AUTHOR (`askane-co`) AND CONTRIBUTORS SHALL NOT BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING DATA LOSS, SYSTEM OR PROCESS INSTABILITY, UNAUTHORIZED ACCESS CAUSED BY USER CONFIGURATION, OR BUSINESS INTERRUPTION) ARISING OUT OF THE USE OF OR INABILITY TO USE ASKANE.

---

## Русская версия (Подробные условия использования и правовой дисклеймер)

1. **Связь с лицензией MIT:** Весь исходный код и официальные сборки Askane распространяются под [MIT License](LICENSE). Настоящий документ не отменяет и не сужает права, предоставляемые лицензией MIT, а уточняет назначение инструмента, границы безопасности, отсутствие сбора данных и условия добровольной поддержки проекта.
2. **Назначение ПО и ответственность пользователя:** Askane является языком программирования общего назначения, компилятором, стековой виртуальной машиной и рантаймом для сценариев, автоматизации и 2D/медиа приложений.
   - Привилегированные возможности (`--unsafe`, переменная `ASKANE_ENABLE_UNSAFE_MEM=1` для модуля `mem`, запуск процессов `process.run`, доступ к буферу обмена/вводу `clipboard`/`input`, файловая система `fs` и сеть `net`/`http`/`ws`) предназначены исключительно для разработки, отладки, обучения и администрирования собственных систем либо систем с явного согласия их владельца.
   - Запрещается использовать Askane для неправомерного доступа к компьютерной информации, незаконного вмешательства в память чужих процессов, обхода систем защиты, атак типа отказа в обслуживании, создания вредоносного ПО или иных действий, нарушающих применимое законодательство.
   - Автор (`askane-co`) не проверяет и не одобряет сторонние скрипты `.ask`, кэши `.askc` или пакеты `ASKANE-PAK` (`.pak`/`.exe`), созданные третьими лицами. Всю юридическую и техническую ответственность за написание, сборку и запуск кода несёт сам пользователь.
3. **Границы песочницы и целостности бандлов:**
   - Песочница Askane (`default-deny`) работает внутри процесса ВМ и ограничивает права скрипта флагами доступа, однако **не является заменой изоляции на уровне ОС** (виртуальной машины, контейнера или отдельной ограниченной учётной записи). Недопустимо запускать недоверенный или враждебный код на системах с чувствительными данными без изоляции на уровне ОС.
   - Использование `--unsafe`, `ASKANE_ENABLE_UNSAFE_MEM=1` и расширенных флагов (`--allow-*`) снимает ограничения на риск самого пользователя.
   - Проверка `SHA-256` в `ASKANE-PAK` (`askane bundle`) контролирует целостность данных от повреждения или подмены, но **не является электронной подписью** и не подтверждает доверенность автора стороннего бандла.
4. **Нулевая телеметрия и конфиденциальность:** Клиент CLI, виртуальная машина, LSP-сервер и Askane Studio v2 работают полностью локально. Askane не собирает и не отправляет автору аналитику, телеметрию, дампы или персональные данные. Локально создаются только явные артефакты работы пользователя (например, кэш `__askcache__/`, файлы пользователя или настройки, сохранённые по команде самого пользователя). При использовании внешних площадок (GitHub, DonationAlerts, Boosty) обработка данных и платежей регулируется исключительно правилами и политиками этих площадок.
5. **Добровольная поддержка и донаты:**
   - Переводы через DonationAlerts (`https://dalink.to/askane`) являются исключительно **добровольным безвозмездным подарком** (дарением) на поддержку автора без каких-либо встречных обязательств.
   - Донаты не создают договора оказания услуг, SLA, обязательств по доработке конкретных функций, приоритетному исправлению багов, передаче авторских/исключительных прав или управлению проектом, а также не подлежат возврату (за исключением случаев, прямо предусмотренных законом или офертой платёжной платформы).
   - Если в будущем на сторонних подписочных площадках (например, Boosty) появятся отдельные платные уровни или цифровой контент, такие операции будут регулироваться исключительно офертой конкретной площадки и применимыми нормами налогового и потребительского права.
6. **Отказ от гарантий и ограничение ответственности:** Askane и связанные материалы предоставляются «КАК ЕСТЬ» («AS IS») без каких-либо прямых или подразумеваемых гарантий, включая гарантии пригодности для конкретной цели, бесперебойной работы или абсолютной непробиваемости изоляции. В максимальной степени, допускаемой применимым правом, автор (`askane-co`) и контрибьюторы не несут ответственности за любой прямой, косвенный, случайный или сопутствующий ущерб, потерю данных, сбои процессов или последствия запуска сторонних скриптов и бандлов.
