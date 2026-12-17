# Windows desktop recorder
Windows-first MVP on `feat/windows-recorder`; delivery `ask-on-risk` (local commits only). First gate: Windows MSVC Rust smoke build, then `cargo test --workspace` and target Windows media checks. Forecast: >400 authored lines, split on verified work units, no publication authorized.

## Specs

- **S1** — «Vamos a crear un plan para crear un app de escritorio (preferiblemente en rust o c++ para priorizar la mejora en consumo de recursos y velocidad), esta app será una grabadora de pantalla optimizada para luego mandar estos vídeos a la ia». Selected: «Sí: Windows primero (recomendado)». Accepted plan: start with Rust, capture window or monitor, benchmark the native path before promising hardware acceleration or fallback.
- **S2** — «debe contar con su propio mcp para que la ia se conecte y pueda hacer cosas útiles como grabar la pantalla si se pide (iniciando la aplicación), conseguir los datos de cualquiera de los vídeos grabados, del último». Selected: «Sí: confirmar cada inicio (recomendado)»; «Gentle Shell / Pi (recomendado)»; «Sí: local por defecto (recomendado)»; «Sí: video y datos seleccionables (recomendado)». Accepted plan: separate authorization for disclosure; no capture before local acceptance, no content leaves without explicit authorization, and “latest” means last finalized recording.
- **S3** — «cada vez que revise un vídeo hará un pequeño resumen del mismo y lo guardará de la misma manera que hace engram para poder recuperarlo facilmente en cualquier momento». Selected: «Sí: resumen por revisión (recomendado)». Accepted plan: append completed timestamped summaries, not on reads; search them.
- **S4** — «La aplicación en sí debe ser sencilla de usar y poder invocarse con atajos de teclado, la idea sería grabar la pantalla o aplicación que se pida, tener herramientas con atajos de teclado para hacer que el ratón deje una estela o para "bloquear la pantalla" y que se sobreponga un lienzo transparente para poder pintar sobre la pantalla, cuando se quite este lienzo con el mismo atajo, se borraría lo que hay en él, habría que tener herramientas de pintado como un rotulador con colores a elegir, una goma, flechas, etc, todo lo que consideres útil». Selected: «Sí: congelar y anotar (recomendado)». Accepted plan: freeze base only, annotations evolve and are captured once, discard canvas on return to live.
- **S5** — «También quiero que cada vídeo se guarde en una carpeta en conjunto a datos que puedan ser útiles para la ia como una transcripción con whisper». Selected: «Micrófono y audio del sistema desde el MVP»; «Sí: audio según el objetivo (recomendado)»; «Sí: micrófono activo, audio del sistema en silencio». Accepted plan: separate mic/source choice, process-tree loopback labeled accurately for app capture, no silent substitution of global mix, and local Whisper outside the recording path.
- **S6** — «También quiero que durante la grabación hayan herramientas útiles como pausar la grabación, guardar captura de pantalla (junto a su punto en la grabación) y parar la grabación». Accepted plan: pause excludes both audio and video from the media timeline; resume same recording; stop while active or paused; finalized video independent of Whisper. Acceptance example proposed and accepted with the plan: «grabar **12 segundos**, pausar **10**, reanudar y guardar una captura **3 segundos después**. La captura tiene que aparecer en **`00:15`**, no en `00:25`».
- **S7** — «la captura de pantalla debe dejar seleccionar la sección de la pantalla que se quiere capturar». Accepted plan: «Si abrís el selector en `00:15` y confirmás en `00:18`, la captura queda vinculada a `00:15`»; use the composed frame at invocation, no picker graphics in the video, bounded by the recording source; `Esc` saves nothing.
- **S8** — «Quiero que se haga lo más limpio, eficiente y rápido posible, paralelizando con multiples agentes, reparte la carga entre workers de claude, openai y agy». Accepted allocation: OpenAI capture, Claude interaction, agy archive, parent integration and MCP; independent surfaces only.

## Tasks

- **T1** — S1/S6/S7/S8 — parent, establish Windows Rust build and shared recording timeline; all media timestamps exclude pause — blocked for execution: Windows SDK 26100 install must be completed from a user-elevated session — source pending verification.
- **T2** — S1/S4/S5/S6/S7 — OpenAI worker, native capture/audio/encode proof and source frame interface — in progress (source first; SDK required for executable checks) — Risk: item 4 (media pipeline and audio/video ordering) — commit pending.
- **T3** — S4/S6/S7 — Claude worker, recorder interaction and selection/annotation unit with fixtures — pending — commit pending.
- **T4** — S3/S5/S6/S7 — agy staged worker, local recording package, review history/search and Whisper integration — pending — Risk: item 1 (correctness of file finalization) — commit pending.
- **T5** — S2/S3 — parent, local MCP bridge, approval, queries, review completion and scoped sharing — pending — Risk: item 2 (permissions and content disclosure) — commit pending.
- **T6** — S1–S8 — parent, integration, keyboard workflows and Pi/Windows acceptance — pending — commit pending.

## Log

**L1 — Original request**

```text
<skill name="grill-with-docs" location="C:\Users\joseg\.agents\skills\grill-with-docs\SKILL.md">
References are relative to C:\Users\joseg\.agents\skills\grill-with-docs.

Call the Skill tool twice, for "grilling" and "domain-modeling".
</skill>

Vamos a crear un plan para crear un app de escritorio (preferiblemente en rust o c++ para priorizar la mejora en consumo de recursos y velocidad), esta app será una grabadora de pantalla optimizada para luego mandar estos vídeos a la ia, debe contar con su propio mcp para que la ia se conecte y pueda hacer cosas útiles como grabar la pantalla si se pide (iniciando la aplicación), conseguir los datos de cualquiera de los vídeos grabados, del último, cada vez que revise un vídeo hará un pequeño resumen del mismo y lo guardará de la misma manera que hace engram para poder recuperarlo facilmente en cualquier momento, etc. La aplicación en sí debe ser sencilla de usar y poder invocarse con atajos de teclado, la idea sería grabar la pantalla o aplicación que se pida, tener herramientas con atajos de teclado para hacer que el ratón deje una estela o para "bloquear la pantalla" y que se sobreponga un lienzo transparente para poder pintar sobre la pantalla, cuando se quite este lienzo con el mismo atajo, se borraría lo que hay en él, habría que tener herramientas de pintado como un rotulador con colores a elegir, una goma, flechas, etc, todo lo que consideres útil. También quiero que cada vídeo se guarde en una carpeta en conjunto a datos que puedan ser útiles para la ia como una transcripción con whisper. Quiero que se haga lo más limpio, eficiente y rápido posible, paralelizando con multiples agentes, reparte la carga entre workers de claude, openai y agy
```

**L2** — «También quiero que durante la grabación hayan herramientas útiles como pausar la grabación, guardar captura de pantalla (junto a su punto en la grabación) y parar la grabación».

**L3** — «la captura de pantalla debe dejar seleccionar la sección de la pantalla que se quiere capturar».

**L4** — Authorization: «adelante con la implementación». Toolchain decision: «Autorizo Rust y el SDK si hace falta». Repository baseline `5a24312`; only `.gitattributes` tracked. Native review mode confirmed off (global). `winget` exited 16 with no applicable user-scope installer; began official Rustup route with SHA-256 verification. Visual Studio C++ tools found. Rustup 1.29.3 installed after retrieving the checksum as a file against the pinned archive; Rust/Cargo 1.100.1, x86_64-pc-windows-msvc. Smoke compile first found Git's `link.exe`; targeting the actual VS linker then produced `LNK1181` for `kernel32.lib`. Non-elevated Visual Studio Installer returned 5007 (passive command requires elevation); elevated installation was canceled by Windows at UAC. Do not retry elevation automatically. The recording timeline test target initially failed `cargo check --workspace --tests` (E0432: missing types), then type-checked with implementation. Linking and running its two tests remain pending.
