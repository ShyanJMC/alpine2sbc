# alpine-sbc-builder — Especificación de mejoras v3

Este documento describe las mejoras de arquitectura, seguridad y funcionalidad que deben implementarse en `alpine-sbc-builder`. Se basa en iteraciones de diseño previas y asume que el proyecto ya tiene la estructura base funcionando (Phase 1-7 del build, config.toml, board.toml, sistema de chroot con bwrap + qemu-aarch64-static).

**Instrucción crítica al agente:** después de implementar cada sección, actualizá `CLAUDE.md` con las decisiones técnicas relevantes y `README.md` con la documentación de usuario correspondiente. Ambos archivos deben reflejar el estado final del proyecto después de todas las mejoras.

**Cambios estructurales v3:**
- Alpine **edge** es el default (antes se fijaba a una versión concreta). El campo `alpine_version` acepta `"edge"` o números de versión estable como `"3.21"`.
- Los boards ahora soportan **variantes** (`boards/{board}/variants/{variant}.toml`) para hardware con el mismo SoC pero periféricos distintos (ej: Orange Pi 5 con RK3588S vs Orange Pi 5 Plus con RK3588).
- Nuevo comando `retrieve-kernel-information` que genera/actualiza `kernel-info.json` con información de kernels de Armbian disponibles por family. El archivo se committea al repositorio; el maintainer lo actualiza periódicamente.
- El `config.toml` soporta referenciar kernels de Armbian por nombre de family (`family = "rockchip64-current"`) resuelto vía `kernel-info.json`, además de la especificación explícita via URL + branch + commit.

---

## Índice

1. [Estado persistente y `--resume`](#1-estado-persistente-y---resume)
2. [Cleanup robusto con `Drop`](#2-cleanup-robusto-con-drop)
3. [Verificación de imagen post-build](#3-verificación-de-imagen-post-build)
4. [Modo `--dry-run`](#4-modo---dry-run)
5. [Redacción de secretos en logs](#5-redacción-de-secretos-en-logs)
6. [Reproducibilidad con `build.lock`](#6-reproducibilidad-con-buildlock)
7. [Validación profunda de `board.toml`](#7-validación-profunda-de-boardtoml)
8. [Retry de red con backoff](#8-retry-de-red-con-backoff)
9. [Hooks personalizados](#9-hooks-personalizados)
10. [Observabilidad en tiempo real](#10-observabilidad-en-tiempo-real)
11. [Testing del builder](#11-testing-del-builder)
12. [Documentación generada por build](#12-documentación-generada-por-build)
13. [Multi-imagen con herencia de configs](#13-multi-imagen-con-herencia-de-configs)
14. [Firma de imágenes con minisign](#14-firma-de-imágenes-con-minisign)
15. [Hardening de seguridad del sistema base](#15-hardening-de-seguridad-del-sistema-base)
16. [Soporte Podman rootless completo](#16-soporte-podman-rootless-completo)
17. [Health checks semánticos](#17-health-checks-semánticos)
18. [Múltiples usuarios](#18-múltiples-usuarios)
19. [Firstboot con regeneración de claves SSH](#19-firstboot-con-regeneración-de-claves-ssh)
20. [Modo `flash` integrado](#20-modo-flash-integrado)
21. [CVE tracking (reporte)](#21-cve-tracking-reporte)
22. [Sistema de variantes de boards](#22-sistema-de-variantes-de-boards)
23. [Sistema de información de kernels de Armbian](#23-sistema-de-información-de-kernels-de-armbian)
24. [Alpine edge como default](#24-alpine-edge-como-default)
25. [Actualización de CLAUDE.md y README.md](#25-actualización-de-claudemd-y-readmemd)

---

## Principios generales

Estos principios aplican a todas las mejoras. El agente debe respetarlos en cada sección:

- **Rust idiomático.** Usar tipos fuertes en lugar de strings sin validar. `Result<T>` con contexto via `anyhow::Context`. RAII para todos los recursos (archivos, directorios, locks).
- **Sin root en el host.** Todas las operaciones del builder deben funcionar como usuario normal. Cuando se necesite "root" es siempre dentro de un chroot via `bwrap`, nunca escalada real.
- **Errores claros y accionables.** Cada mensaje de error debe incluir (1) qué pasó, (2) por qué pasó si es deducible, y (3) cómo arreglarlo o dónde investigar.
- **Fail fast.** Validar todo lo posible en Phase 1 (Validate) antes de ejecutar operaciones costosas.
- **Logging estructurado.** Los logs ya van a `logs/info.log` y `logs/error.log` con timestamps. Todas las mejoras deben usar el logger existente, no `println!` directo excepto para output explícito al usuario (como el dry-run).
- **Secretos nunca en logs.** Usar los tipos `Secret<T>` y `CommandArg` de la sección 5 en todos los lugares donde se manipulen secretos.
- **Modularidad por board.** La información específica del hardware va en `boards/{board}/`. El core del builder no debe contener valores específicos de ningún board.
- **Modularidad por arch.** Aunque por ahora solo se soporta aarch64, el código debe estar estructurado de forma que agregar `armv7` o `riscv64` no requiera cambios masivos.

---

## 1. Estado persistente y `--resume`

### Problema

La compilación del kernel tarda entre 45 y 120 minutos. Si el builder falla en cualquier fase posterior (Phase 5 rootfs por un paquete inexistente, Phase 6 image por un offset incorrecto), repetir todo desde cero es prohibitivo. Necesitamos estado persistente para reanudar.

### Solución

Archivo `{workdir}/.state.toml` que registra el estado de cada fase, generado y mantenido por el builder.

### Estructura del archivo

```toml
[meta]
builder_version = "0.1.0"
config_hash = "sha256:abc123..."    # SHA-256 de config.toml + board.toml + variant.toml
board = "orangepi5"
variant = "plus"
started_at = "2025-04-17T10:00:00Z"
last_updated_at = "2025-04-17T11:23:45Z"

[phases.validate]
status = "completed"                 # pending | running | completed | failed | skipped
started_at = "2025-04-17T10:00:00Z"
completed_at = "2025-04-17T10:00:01Z"
duration_secs = 1

[phases.kernel]
status = "completed"
duration_secs = 4784
[phases.kernel.artifacts]
"artifacts/linux-orangepi5-plus-6.1.75-r0.apk" = "sha256:..."
[phases.kernel.meta]
source_commit = "a3f9c12d8e..."
kernel_version = "6.1.75"
armbian_family = "rockchip64-current"

[phases.rootfs]
status = "failed"
failed_at = "2025-04-17T11:21:00Z"
error = "apk: package 'nonexistent-pkg' not found in any repository"

[phases.image]
status = "pending"
```

### Comportamiento

- El builder crea `.state.toml` al inicio de Phase 1 y lo actualiza después de cada fase.
- Escritura atómica: escribir a `.state.toml.tmp` y hacer `rename` para evitar corrupción si el proceso muere.
- El flag `--resume` hace que el builder lea el estado existente y salte las fases `completed`.
- Si `config_hash` cambió desde el último build, el builder calcula qué fases están invalidadas según esta tabla:

| Cambio en config | Invalida |
|---|---|
| `kernel.build.branch` o `commit` | kernel → rootfs → image |
| `kernel.mode` | kernel → rootfs → image |
| `uboot.*` | uboot → image |
| `packages.*` | rootfs → image |
| `user*` o `sudo.*` | rootfs → image |
| `services.enable` | rootfs → image |
| `network.*` | rootfs → image |
| `image.image_size_mib` | image |
| `image.hostname`, `image.timezone` | rootfs → image |
| `publish.*` | publish |

- Antes de saltar una fase, el builder verifica que los artefactos que produjo siguen existiendo y tienen el checksum registrado. Si no, esa fase se reejecuta.
- Estado `running` al reanudar significa que el proceso murió durante esa fase: se trata como `failed` y se reejecuta desde cero.

### Lockfile del workdir

`{workdir}/.lock` con el PID del proceso que tiene el workdir abierto. Al inicio, verificar que no exista o que el proceso dueño ya no esté vivo. Se elimina vía `Drop` al terminar. Previene que dos instancias corran sobre el mismo workdir.

### CLI

```
--resume          Continuar desde la última fase completada.
--clean           Borrar el workdir antes de empezar. Incompatible con --resume.
```

Si existe `.state.toml` y no se pasa ni `--resume` ni `--clean`, el builder falla con mensaje claro pidiendo que el usuario elija.

---

## 2. Cleanup robusto con `Drop`

### Problema

Bind-mounts huérfanos, imágenes parciales de varios GB, procesos zombie de `bwrap`, y archivos temporales no limpiados acumulan basura y en el peor caso pueden dañar el sistema del usuario.

### Solución

Cada recurso adquirido se representa con un struct cuyo `Drop` lo libera. RAII estricto: nunca adquirir un recurso sin envolver en guard.

### Guards necesarios

- `TempDir` — crea y destruye un directorio. Método `.persist()` para cuando el directorio debe sobrevivir.
- `TempFile` — idem para archivos individuales.
- `ChrootEnv` — envuelve un directorio de chroot. Cleanup elimina qemu-aarch64-static copiado y el directorio completo. Fallback con bwrap si hay problemas de permisos.
- `ImageFile` — guard para el `.img` durante ensamblaje. Si el build falla antes de `.finalize()`, el `.img` parcial se elimina.
- `WorkdirLock` — el lockfile del punto 1.

### Manejo de señales

Instalar handlers de `SIGTERM` y `SIGINT` usando el crate `signal-hook`. Los handlers solo setean un `Arc<AtomicBool>` (safe para signal handlers). Los comandos largos (kernel compilation especialmente) chequean la flag periódicamente y retornan `Err` limpiamente. El error propaga hacia arriba, todos los `Drop` se ejecutan en orden inverso, y el estado queda marcado como `failed` con mensaje "interrupted".

### Regla inflexible en los `Drop`

Nunca `unwrap()` ni `?` dentro de `Drop`. Si algo falla durante cleanup, usar `log::error!` con un mensaje que incluya el path y un comando manual para el usuario. Panic en Drop durante otro panic aborta el proceso — hay que evitarlo.

### Subcomando `clean`

```
alpine-sbc-builder clean [--workdir PATH]
```

Verifica que no haya build activo (lockfile), muestra el tamaño que se va a liberar, y borra. Útil para el usuario que quiere resetear manualmente.

---

## 3. Verificación de imagen post-build

### Problema

Las herramientas externas (`sfdisk`, `mke2fs`, `dd`) reportan éxito en operaciones individuales sin saber si la imagen final es booteable. Fallas silenciosas comunes: U-Boot en offset incorrecto, boot partition sin espacio para extlinux.conf, rootfs sin inodes suficientes, initramfs sin módulos críticos.

### Solución en dos capas

**Capa 1 — Verificación lógica (al final de Phase 5, antes de ensamblar imagen):** opera sobre el directorio `{workdir}/rootfs/`. Más barata, mensajes más claros porque trabaja con archivos individuales.

Verificaciones:
- `boot/vmlinuz-{board_name}` existe y tiene magic ARM64 correcto (offset 0: `4D 5A 00 00`, offset 0x38: `41 52 4D 64`).
- DTB existe y tiene magic DTB (`D0 0D FE ED`) con tamaño declarado coincidente con tamaño real.
- `boot/initramfs-{board_name}` existe, es mayor a 512KB, y contiene `/init` y los módulos requeridos según `board.toml`.
- `boot/extlinux/extlinux.conf` existe y todos sus paths (KERNEL, INITRD, FDT) apuntan a archivos reales.
- `/lib/modules/{kernel_version}/modules.dep` existe (depmod corrió).
- Archivos base: `bin/busybox`, `sbin/openrc`, `etc/inittab`, `etc/hostname`, `etc/fstab`, `etc/apk/repositories`.
- Usuarios configurados existen en `etc/passwd`.
- Estimación de inodes vs file count: advertir si más del 80% de los inodes estimados se van a usar.

**Capa 2 — Verificación estructural (al final de Phase 6, después de escribir el `.img`):** opera sobre el archivo raw.

Verificaciones:
- `sfdisk --verify` pasa.
- Número y tipo de particiones coincide con `board.toml`.
- En el offset `uboot_offset_kib * 1024`: magic del U-Boot correcto según SoC family (Rockchip: `52 4B 53 44` "RKSD" o `52 4B 42 4F` "RKBO").
- Partición boot en su offset tiene BPB signature válido de FAT (`EB xx 90`) y signature `55 AA` en bytes 510-511 de su primer sector.
- Con mtools: `mdir -i image@@offset` muestra que `extlinux/extlinux.conf` existe.
- Partición rootfs en su offset tiene superblock magic de ext4 (`53 EF` en offset 56 del superblock, que está en offset 1024 de la partición).
- `e2fsck -n -f image?offset=N` reporta filesystem limpio.
- Tamaño total de la imagen coincide con el esperado (no truncado).

### Comportamiento

Las verificaciones acumulan errores en un `Vec<String>` y los reportan todos juntos al final de cada capa. No abortar en el primer error — mostrar todos para que el usuario pueda arreglar todo de una vez.

Si alguna verificación falla, el build falla antes de comprimir/publicar. La imagen parcial se elimina vía el `Drop` del `ImageFile`.

### Dependencias

Agregar a `Cargo.toml`:
- `serde_json` para parsear output de `sfdisk --json`

Agregar a checks de dependencias del host en Phase 1:
- `e2fsck` (e2fsprogs)
- `mdir` (mtools, ya requerido)
- `cpio` (para inspección de initramfs — opcional, degrada a warning si no está)

---

## 4. Modo `--dry-run`

### Problema

El usuario no tiene forma de ver qué hará el builder antes de ejecutarlo. Para build que tarda horas, esto es un riesgo real.

### Solución

Separar **planificación** de **ejecución** via el tipo `Action` y el trait `Phase`.

### El tipo `Action`

Enum que representa cada operación atómica. Variantes principales:

- `CreateDir { path }`
- `RemoveDir { path }`
- `CopyFile { src, dst }`
- `WriteFile { path, content_preview, content }` — `content_preview` es string corto para logs, `content` es el bytes real para escribir.
- `ExtractTar { archive, dest, strip_components }`
- `Download { url, dest, expected_sha256, cache_hit }`
- `RunCommand { program, args, env, cwd, description }` — `args` es `Vec<CommandArg>` (ver sección 5), no `Vec<String>`.
- `RunInChroot { chroot_root, command, env, description }`
- `RunInChrootWithStdin { chroot_root, command, stdin_content: SecretString, description }` — para pasar contraseñas u otros secretos via stdin sin que aparezcan en logs.
- `CreateImageFile { path, size_mib }`
- `WritePartitionTable { image, sfdisk_script }`
- `WriteAtOffset { image, source, offset_bytes, description }`
- `PopulatePartition { image, source_dir, offset_bytes, size_bytes, filesystem, label }`
- `Compress { input, output, algorithm }`
- `Publish { files, destination, method }`
- `Note { message }` — no-op, solo para output del dry-run.
- `Section { title, actions }` — grupo jerárquico para output organizado.

Cada `Action` implementa `describe(&self) -> String` que retorna una línea legible para dry-run.

### El trait `Phase`

```
trait Phase {
    fn name(&self) -> &str;
    fn plan(&self, config, board, workdir) -> Result<Vec<Action>>;
    fn execute(&self, plan, executor) -> Result<()> { ... default ... }
}
```

`plan()` solo hace operaciones de lectura (parse configs, leer caché, requests HTTP pequeños tipo HEAD o manifest.toml). Nunca modifica estado.

### El `ActionExecutor`

Struct con `dry_run: bool`. En `execute()`:
- Si `dry_run` → imprime la descripción del action con indentación jerárquica (Sections anidan).
- Si no → ejecuta el action real.

Los `Action::Section` en dry-run imprimen su título y recuren sobre sus sub-actions con indentación mayor.

Los downloads cacheados en dry-run se marcan como `[cached]` y no se consideran parte del trabajo pendiente.

### Output del dry-run

Debe incluir al final un resumen con:
- Tiempo estimado basado en `kernel.mode` (build: 60-120 min, apk/firmware: pocos min)
- Espacio en disco estimado (suma de kernel source + chroot + rootfs + image)
- Nombre del archivo de output

### Integración con logging

En dry-run, el logger sigue escribiendo a archivo, pero el output estructurado del dry-run va a stdout directo (no por el logger) para que sea visualmente claro. El logger registra "DRY RUN mode activated" en `info.log`.

### Dependencias

Agregar a `Cargo.toml`:
- `console = "0.15"` para estilos (dim, colors) en el output del dry-run.

---

## 5. Redacción de secretos en logs

### Problema

El `cmd.rs` loguea cada comando antes de ejecutarlo. Si el comando contiene tokens, hashes de password, o claves, quedan en los logs. Los logs se adjuntan a issues de GitHub, se pegan en chats de soporte, se almacenan en CI con retención indefinida.

### Solución en capas

**Capa 1 — Tipo `Secret<T>`:**
```
pub struct Secret<T: Clone>(T);
impl<T: Clone> Debug for Secret<T> { fmt: "[REDACTED]" }
impl<T: Clone> Display for Secret<T> { fmt: "[REDACTED]" }
// Solo .expose() o .expose_owned() dan acceso al valor real.
```

Type alias `SecretString = Secret<String>` con helpers `::from_env(var_name)` y `::from_string(s)`.

**Capa 2 — Deserialización:**
Deserializer custom para que campos del config como `password_hash` se conviertan directamente de `String` del TOML a `SecretString` sin pasar por un `String` intermedio que pueda aparecer en un error de serde.

Campos en el config que son `SecretString`:
- `user[].password_hash`
- `user[].password_plain` (si existe)
- Cualquier token leído de env var

**Capa 3 — `CommandArg`:**
```
pub enum CommandArg {
    Plain(String),
    Secret(SecretString),
    SecretWithHint { hint: String, value: SecretString },
}
```

`as_str_for_exec()` retorna el valor real para pasarlo al proceso.
`as_str_for_display()` retorna `"[REDACTED]"` o el hint.

La variante `Action::RunCommand` usa `Vec<CommandArg>` en lugar de `Vec<String>`. El executor construye el `Command` real con `as_str_for_exec()` y loguea con `as_str_for_display()`.

**Capa 4 — Sanitización de URLs:**
Función `sanitize_url_for_log(url)` que reemplaza valores de query params cuyos nombres matcheen patrones de secretos (`token`, `access_token`, `api_key`, `key`, `secret`, `password`, `X-Amz-Signature`, `X-Amz-Security-Token`, `sig`, `signature`) con `[REDACTED]`.

**Capa 5 — Entorno limpio:**
Los procesos hijo no heredan el entorno del shell. Lista explícita de variables seguras que sí se heredan:
```
PATH, HOME, USER, LOGNAME, LANG, LC_ALL, TERM, TMPDIR, TMP, TEMP
```

Función `audit_host_environment()` en Phase 1 que verifica si el shell tiene variables con nombres sospechosos (`GITHUB_TOKEN`, `AWS_*`, `NPM_TOKEN`, etc.) y avisa al usuario que no se pasarán a subprocesos. Sin bloquear — solo informativo.

**Capa 6 — Filtro del logger:**
El `SecureLogger` custom con patrones de secretos conocidos (`ghp_`, `ghs_`, `github_pat_`, `AKIA`, `$6$`, `$5$`, `$2b$`, `BEGIN RSA`, `BEGIN OPENSSH`, `Authorization: Bearer`, `Authorization: Token`). Cualquier mensaje de log que contenga estos patrones se redacta automáticamente antes de escribir al archivo, como defensa de último recurso.

Permisos de los archivos de log: `0o600` (solo el dueño puede leer).

### `password_plain` handling

Si el config contiene `password_plain`, el builder:
1. Loguea un warning explicando que solo es aceptable para testing.
2. Hashea via `openssl passwd -6` pasando el plaintext por stdin (nunca como argumento, porque argumentos aparecen en `ps aux`).
3. Continúa el build con el hash.

### Paso de password al chroot

El `chpasswd -e` dentro del chroot recibe `"{username}:{hash}"` por stdin, nunca como argumento. Usar `Action::RunInChrootWithStdin`.

### Dependencias

Agregar a `Cargo.toml`:
- `chrono = { version = "0.4", features = ["serde"] }` para timestamps en logs.

Considerar pero no requerir:
- `zeroize` para borrar secretos de memoria en `Drop`. Documentar limitación si no se usa.

---

## 6. Reproducibilidad con `build.lock`

### Problema

Sin commits fijos, dos builds del mismo `config.toml` en momentos distintos pueden producir imágenes diferentes. Esto rompe bisección de bugs, causa divergencia entre miembros de equipo, y es vulnerable a supply chain attacks si el upstream se compromete.

### Solución

Archivo `build.lock` en el directorio del proyecto (no en el workdir) que registra commits exactos y versiones de todo lo usado.

### Estructura

```toml
[meta]
builder_version = "0.1.0"
generated_at = "2025-04-17T10:00:00Z"
config_hash = "sha256:abc123..."
board = "orangepi5"
variant = "plus"

[alpine]
# "edge" o número de versión como "3.21"
version = "edge"
# URL desde la que se descargó el minirootfs
url = "https://dl-cdn.alpinelinux.org/alpine/edge/releases/aarch64/alpine-minirootfs-20250417-aarch64.tar.gz"
sha256 = "a1b2c3d4..."
# Para builds reproducibles con edge, el snapshot del APKINDEX que se usó
# (sin esto, un build del mismo día puede obtener paquetes distintos)
apkindex_main_sha256 = "sha256:111..."
apkindex_community_sha256 = "sha256:222..."
# Fecha del snapshot del índice — para debugging
apkindex_retrieved_at = "2025-04-17T10:00:05Z"

[kernel]
mode = "build"
# Si el usuario especificó family, se preserva aquí
armbian_family = "rockchip64-current"
# Valores resueltos del family en el momento del build
source = "https://github.com/armbian/linux-rockchip.git"
branch = "rk-6.1-rkr4"
commit = "a3f9c12d8e1b4567890abcdef1234567890abcd"
kernel_version = "6.1.75"
config_hash = "sha256:fedcba..."        # hash del .config normalizado
apk_sha256 = "sha256:1234..."

[uboot]
mode = "prebuilt"
url = "https://.../u-boot-orangepi5-plus-spi.bin"
sha256 = "sha256:abcdef..."

[packages.installed]
# Nombre → versión exacta (P: y V: de /lib/apk/db/installed)
"alpine-base" = "3.22.0-r0"
"busybox" = "1.37.0-r10"
# ... todos, incluyendo deps transitivas

[image]
output_sha256 = "sha256:..."
output_size_bytes = 2147483648
```

### Flags del CLI

```
--locked          Requiere build.lock. Usa commits/versiones exactos. Falla si
                  config.toml diverge en campos críticos.
--update-lock     Actualiza build.lock con las versiones del build actual.
                  Implícito cuando no existe build.lock.
```

`--locked` y `--update-lock` son mutuamente excluyentes.

### Comportamiento

**Build normal sin lock existente:**
1. `git ls-remote` para obtener el commit HEAD de la branch configurada antes de clonar.
2. Clone con `--depth=1` del commit exacto (GitHub lo soporta; fallback a fetch + checkout si no).
3. Después de build exitoso, escribir `build.lock` con todos los commits, checksums y versiones.

**Build con `--locked`:**
1. Cargar `build.lock`.
2. Verificar compatibilidad con `config.toml`: campos críticos (`board`, `kernel.mode`, `kernel.build.source`, `kernel.build.branch`, `alpine_version`) deben coincidir.
3. Si hay discrepancias, fallar con mensaje claro listando cada una y ofreciendo las opciones (revertir config, build sin --locked, borrar lock).
4. Usar los commits/versiones del lock para todas las operaciones.
5. `apk add package=version` en lugar de `apk add package`.
6. No actualizar el lockfile al final.

**Build con `--update-lock`:**
1. Build normal sin fijar nada.
2. Al final, actualizar `build.lock`.

### Captura de versiones de paquetes

Después de Phase 5, leer `{rootfs}/lib/apk/db/installed` (formato key:value con bloques separados por líneas vacías, keys `P:` para package name, `V:` para version). Extraer todos los paquetes instalados incluyendo dependencias transitivas. Esto va a `[packages.installed]` del lock.

### Hash del `.config` del kernel

Normalizar el `.config` antes de hashear para evitar variaciones espurias:
1. Filtrar líneas vacías y comentarios.
2. Mantener solo líneas que empiecen con `CONFIG_`.
3. Ordenar alfabéticamente.
4. Hashear con SHA-256.

### Verificación de reproducibilidad (opcional)

Si el usuario pasa `--verify-reproducibility`, al final del build el builder compara el SHA-256 del image output con el guardado en el lockfile. Si difieren, emite warning (no error) explicando las causas legítimas posibles (timestamps en mke2fs, diferencias en herramientas del host).

---

## 7. Validación profunda de `board.toml`

### Problema

Un offset incorrecto en `board.toml` produce una imagen que no bootea y es prácticamente imposible de diagnosticar sin un adaptador serial conectado a las 2AM.

### Solución

Validación en dos fases: estática (Phase 1, sin recursos externos) y dinámica (inicio de Phase 3, con árbol del kernel).

### Tipo `ValidationReport`

Colecciona TODOS los errores antes de retornar (nunca abortar en el primero). Cada error tiene:
- `field`: ubicación en el TOML (ej: `partitions.parts[0].filesystem`)
- `message`: qué está mal
- `fix`: sugerencia concreta de cómo arreglarlo

Warnings son para problemas no-fatales (convenciones rotas, valores inusuales pero legales).

### Validación estática

Campo por campo:

**`board.name`:** no vacío, solo `[a-z0-9_-]+`, debe coincidir con el nombre del directorio.

**`board.soc`:** debe estar en lista de SoCs conocidos (`rk3588`, `rk3588s`, `rk3566`, `rk3568`, `rk3399`, `rk3328`, `h616`, `h618`, `sun50i-h6`). Warn si no (verificación de magic no será posible).

**`board.arch`:** debe estar en lista de arches soportadas (por ahora solo `aarch64`).

**`kernel.dts`:** sin extensión `.dtb`/`.dts`, sin slashes. Warn si no empieza con el SoC name.

**`boot.console`:** formato `device,baud`. Validar que `baud` esté en la lista de valores estándar (9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600, 1500000, 3000000). Error si baud inválido — sin output serial = debugging imposible. Warn si device no matchea prefijos conocidos (`ttyS`, `ttyAMA`, `ttyFIQ`, `ttymxc`, `ttyUSB`, `ttyACM`, `hvc`).

**`boot.extra_cmdline`:** no debe contener `root=`, `rootwait`, `rootfstype=`, `init=` (los agrega el builder).

**`boot.root_part_label`:** debe matchear el label de alguna partición.

**`partitions.scheme`:** `gpt` o `mbr`. Error si es mbr y el SoC empieza con `rk` (Rockchip bootrom requiere GPT).

**`partitions.uboot_offset_kib`:** > 0. Para Rockchip: warn si no es 32 KiB (estándar para RK3588). Error si `uboot_offset_kib * 1024 % 512 != 0`.

**Layout completo — chequeos críticos:**

Calcular regiones:
- Región U-Boot: `[uboot_offset_kib, uboot_offset_kib + uboot_size_kib)`
- Región U-Boot ITB si existe: idem con `uboot_itb_offset_kib` y `uboot_itb_size_kib`
- Para GPT: header ocupa `[0, 17 KiB)`, footer ocupa `[image_size - 17 KiB, image_size)`
- Primera partición empieza en `first_partition_start_kib` (default: 16 MiB = 16384 KiB si el SoC es Rockchip)
- Calcular rango de cada partición sumando sizes secuencialmente

Errores a detectar:
- Solapamiento U-Boot ↔ cualquier partición: error claro indicando el rango de overlap exacto.
- Solapamiento entre particiones.
- Más de una partición con `size_mib = 0` (fill).
- Ninguna partición o más de una con `mountpoint = "/"`.
- Labels duplicados o mountpoints duplicados.
- Suma de tamaños fijos + overhead excede `image_size_mib`.
- Partición ESP sin filesystem `vfat`.
- Partición swap sin filesystem `none` o `swap`.
- ESP más pequeña que 64 MiB: warn (los DTBs + kernel + initramfs pueden no caber).
- Particiones no alineadas a 1 MiB: warn (performance subóptima en eMMC/SD).

### Validación dinámica (contra árbol del kernel)

Al inicio de Phase 3, después de clonar el kernel, antes de compilar:

**DTS existe:** buscar recursivamente `{kernel_tree}/arch/arm64/boot/dts/rockchip/{dts}.dts`. Si no existe, usar levenshtein distance para sugerir candidatos similares (máximo 3, distancia ≤ 5).

**DTS está en el Makefile:** verificar que el `Makefile` del directorio del DTS contiene una línea `dtb-$(CONFIG_ARCH_ROCKCHIP) += {dts}.dtb` (o similar). Si no, `make dtbs` no producirá el DTB.

**Defconfig existe:** `{kernel_tree}/arch/{linux_arch}/configs/{defconfig}` debe existir. Si no, listar los defconfigs disponibles.

**merge_config.sh existe:** `{kernel_tree}/scripts/kconfig/merge_config.sh` debe existir para aplicar config fragments.

### Validación de archivos de boot del board

Estática, corre en Phase 1:

- Si `board.toml` declara `firmware.boot_files`, verificar que cada archivo existe en `boards/{board}/boot/`.
- Archivos que existen pero no están declarados: warn (no se copiarán a la imagen).
- Verificar magic de archivos según extensión:
  - `.dtb` → magic `D0 0D FE ED`
  - Archivos que parecen texto ASCII puro cuando deberían ser binarios → warn.

### Documentación complementaria

Generar `docs/adding-a-board.md` con:
- Checklist de información necesaria antes de empezar (datasheet, esquemático, kernel tree, DTS name, docs del bootloader).
- Valores críticos de bootloader por SoC family (Rockchip, Allwinner, Amlogic).
- Cómo encontrar el DTS correcto (`find` en el árbol + `grep` en Makefile).
- Instrucciones de diagramar el layout de particiones antes de escribirlo.
- Checklist de verificación con hardware real (serial output, boot desde SD, red, SSH, NVMe).

### Dependencias

Para levenshtein distance: implementarlo inline (es ~15 líneas de Rust), no agregar crate.

Para búsqueda recursiva: usar `walkdir` si no está ya en las deps, o implementarlo con `std::fs::read_dir` recursivo.

---

## 8. Retry de red con backoff

### Problema

Descargas HTTP fallan por razones transitorias (timeout, reset, 503, 429). `git clone` puede fallar a mitad. Sin retry, cualquier hiccup rompe el build completo. Especialmente frustrante en CI.

### Solución

Sistema de retry con clasificación de errores permanentes vs transitorios, backoff exponencial con jitter, resume de descargas parciales, y fallback a mirrors.

### Clasificación de errores HTTP

```
200-299 → no es error
301, 302, 307, 308 → transient (curl debería seguirlo; si llega = error de config)
400, 401, 403, 404, 405, 410, 507, 508 → permanent
408, 409, 429 → transient
500, 502, 503, 504 → transient
5xx otros → unknown (retry con precaución)
```

### Clasificación de errores I/O

```
TimedOut, ConnectionReset, ConnectionAborted, BrokenPipe, Interrupted,
WouldBlock, UnexpectedEof → transient

NotFound, PermissionDenied, AddrNotAvailable, InvalidInput, InvalidData → permanent
```

### Estructura `RetryConfig`

```
pub struct RetryConfig {
    max_attempts: u32,        // default: 3
    initial_delay: Duration,   // default: 2s
    backoff_factor: f64,       // default: 2.0
    max_delay: Duration,       // default: 30s
    jitter: bool,              // default: true
}
```

Presets:
- `RetryConfig::default()` para descargas normales.
- `RetryConfig::for_ci()` con max_attempts=5, initial_delay=1s, max_delay=60s.
- `RetryConfig::for_git()` con max_attempts=3, initial_delay=10s, backoff_factor=3.0, max_delay=300s (GitHub rate limiting puede requerir esperas largas).

### Cálculo del delay

```
delay = min(initial_delay * backoff_factor ^ attempt, max_delay)
if jitter:
    delay *= random(0.75, 1.25)  // basado en hash de attempt + timestamp,
                                  // no requiere crate rand
```

### `DownloadSpec`

```
pub struct DownloadSpec {
    url: String,
    dest: PathBuf,
    expected_sha256: Option<String>,
    description: String,
    retry: RetryConfig,
    resumable: bool,
}
```

### `download_with_retry()`

1. Si `dest` existe y el checksum coincide → skip, log "Using cached".
2. Si `dest` existe con checksum diferente → borrar.
3. Para cada intento:
   a. Si resumable y existe descarga parcial, usar `curl --continue-at -`.
   b. Ejecutar curl con flags: `--location --silent --show-error --fail --connect-timeout 30 --max-time 3600 --retry 0`.
   c. User-Agent: `alpine-sbc-builder/{version}`.
   d. Si curl falla: extraer código HTTP del stderr. Clasificar. Si permanent, fallar inmediatamente. Si transient, esperar y reintentar.
   e. Si curl OK: verificar checksum. Si incorrecto, borrar y reintentar (considera potencial corrupción en tránsito).
4. Después de max_attempts: fallar con mensaje claro incluyendo URL, descripción, y sugerencia de chequear red.

### Mirror fallback para Alpine

Lista estática de mirrors:
```
https://dl-cdn.alpinelinux.org/alpine
https://mirror.aarnet.edu.au/pub/alpine
https://ftp.halifax.rwth-aachen.de/alpine
https://mirrors.tuna.tsinghua.edu.cn/alpine
https://mirror.leaseweb.com/alpine
```

Probar cada uno en orden. Si uno da checksum incorrecto → error crítico (posible ataque), fallar sin seguir con otros mirrors. Si uno da 404/timeout → probar siguiente.

### `git clone` con retry

Implementar wrapper propio en lugar de usar el retry interno de curl porque git no lo expone. Manejo específico:

1. Para cada intento:
   a. Si hay clone parcial del intento anterior, borrarlo completamente antes de reintentar.
   b. `git init` + `git remote add origin` + `git fetch --depth=1 origin {commit}`.
   c. Fallback si el server no soporta fetch de commit específico: `git fetch --depth=50` + `git checkout {commit}`.
   d. Verificar que el HEAD post-checkout coincide con el commit esperado.

2. Errores permanentes de git (no reintentar):
   - "Repository not found"
   - "Authentication failed"
   - "Permission denied"
   - "fatal: bad object"
   - "fatal: couldn't find remote ref"

3. Env vars para git:
   - `GIT_TERMINAL_PROMPT=0` (no preguntar credenciales interactivamente)
   - `GIT_SSH_COMMAND="ssh -o BatchMode=yes -o StrictHostKeyChecking=no"`
   - Entorno limpio (no heredar el del shell).

### `apk add` con retry dentro del chroot

Wrapper específico para `apk add` en chroot:

1. Cada intento ejecuta `apk add --no-cache --no-progress {packages...}` dentro del chroot.
2. Errores permanentes de apk:
   - "No such package"
   - "package not found"
   - "unsatisfiable constraints"
3. Entre intentos: limpiar `{chroot}/var/cache/apk/` para evitar índices corruptos.
4. Al fallar permanentemente, mensaje claro indicando qué paquete no existe y sugiriendo verificar los repos configurados.

### Verificación de conectividad en Phase 1

Antes de empezar el build, hacer HEAD requests a todas las URLs que el build va a necesitar:
- Alpine CDN (construir URL del release)
- URL de U-Boot prebuilt si aplica
- Repo del kernel source si `kernel.mode = build`
- Repo del kernel APK si `kernel.mode = apk`

Timeout corto (10s connect, 15s total). 404/403 = fatal. Connection failure = fatal. 
Errores reportan todos juntos con URLs sanitizadas (sin tokens).

### Configuración por el usuario

```toml
[network]
max_retries = 3
retry_initial_delay_secs = 2
retry_backoff_factor = 2.0
retry_max_delay_secs = 30
connect_timeout_secs = 30
download_timeout_secs = 3600
ci_mode = false   # si true, usar RetryConfig::for_ci()
```

---

## 9. Hooks personalizados

### Problema

Hay necesidades específicas del entorno que el builder no puede anticipar: compilar módulos out-of-tree, instalar software desde source, configurar servicios con archivos propietarios, integrar con sistemas de secretos externos.

### Solución

Sistema de hooks con tipos bien definidos según su contexto de ejecución.

### Tipos de hooks

| Hook | Contexto | Cuándo corre | Uso típico |
|---|---|---|---|
| `pre_build` | host | antes de Phase 1 | validaciones externas, descargar secretos |
| `post_validate` | host | después de Phase 1 | validaciones adicionales específicas |
| `post_kernel` | host | después de Phase 3 | firmar APK, publicar a repo interno |
| `pre_rootfs` | host | antes de Phase 5 | preparar archivos para rootfs |
| `in_rootfs` | **chroot** | durante Phase 5, después de instalar paquetes | instalar software custom, compilar nativo |
| `pre_initramfs` | **chroot** | durante Phase 5, antes de mkinitfs | agregar módulos al initramfs |
| `post_image` | host | después de Phase 6, antes de comprimir | modificaciones de bajo nivel |
| `on_success` | host | al final si build OK | notificaciones, publicación |
| `on_failure` | host | al fallar cualquier fase | notificaciones de fallo, cleanup externo |

### Variables de entorno

Todas reciben:
```
SBC_BUILDER_VERSION, SBC_BOARD, SBC_VARIANT, SBC_BOARD_DISPLAY, SBC_SOC,
SBC_ALPINE_VERSION, SBC_WORKDIR, SBC_CONFIG, SBC_DRY_RUN, SBC_PHASE
```

`SBC_VARIANT` es string vacío si el board no usa variantes.

Adicionales:
- `post_kernel`: `SBC_KERNEL_VERSION`, `SBC_KERNEL_APK`, `SBC_KERNEL_COMMIT`, `SBC_ARMBIAN_FAMILY` (si se usó family)
- `pre_rootfs`, `in_rootfs`, `pre_initramfs`: `SBC_ROOTFS_DIR` (solo en hooks del host)
- `post_image`: `SBC_IMAGE_PATH`, `SBC_IMAGE_SIZE_MIB`
- `on_success`: `SBC_OUTPUT_PATH`, `SBC_OUTPUT_SHA256`
- `on_failure`: `SBC_FAILED_PHASE`, `SBC_ERROR_MESSAGE`, `SBC_LOG_PATH`

### Formato en config.toml

```toml
[hooks]
pre_build      = "./hooks/pre-build.sh"
post_validate  = "./hooks/post-validate.sh"
post_kernel    = "./hooks/sign-kernel.sh"
pre_rootfs     = "./hooks/prepare-rootfs.sh"
in_rootfs      = "./hooks/customize-rootfs.sh"
pre_initramfs  = "./hooks/configure-initramfs.sh"
post_image     = "./hooks/post-image.sh"
on_success     = "./hooks/notify-success.sh"
on_failure     = "./hooks/notify-failure.sh"

# Timeout por hook (segundos). Default: 300 para host, 1800 para chroot.
in_rootfs_timeout = 1800
```

### Ejecución en el host

- Entorno limpio (no hereda del shell, igual que otros subprocesos).
- Working directory = directorio del config.toml.
- Solo recibe variables `SBC_*`.
- Timeout configurable. SIGTERM al exceder, SIGKILL 5s después si no termina.
- Exit codes:
  - `0`: éxito, continuar.
  - `1-125`: error del hook, build falla.
  - `126`: no ejecutable, error claro.
  - `127`: no encontrado, error claro.
  - `2`: error no fatal (warning + continuar). Útil para hooks de notificación.

### Ejecución en el chroot

- Script se copia temporalmente al chroot.
- Ejecutado via `bwrap` con el mismo mecanismo de otros comandos en chroot.
- Corre como root dentro del chroot (usuario 0 en el namespace).
- Tiene acceso a todos los paquetes instalados, puede hacer `apk add`.
- Al terminar, el script se elimina del chroot.
- No puede acceder a archivos del host (aislamiento de bwrap).

### Comunicación bidireccional

Si el hook escribe a `$SBC_WORKDIR/hook-output/{phase}.toml`, el builder lo lee. Campos soportados:

```toml
# Ejemplo para post_kernel:
[kernel]
signed_apk = "/path/to/signed.apk"   # si presente, el builder usa este en vez del original
```

### Validación en Phase 1

Para cada hook definido:
- Archivo existe en el path especificado.
- Archivo es ejecutable (check de permisos).
- Archivo no está vacío.
- Archivo empieza con shebang válido.

Esto evita builds largos que fallan al final por un hook mal configurado.

### Dry-run

Los hooks no se ejecutan en dry-run. Se imprime:
```
[DRY-RUN] Would execute hook: ./hooks/customize-rootfs.sh
  With environment:
    SBC_BOARD=orangepi5
    SBC_VARIANT=plus
    SBC_WORKDIR=/tmp/build
    ...
```

### Modo `--locked`

Los hooks sí se ejecutan. Emitir warning que los hooks son una fuente potencial de no-reproducibilidad.

### Documentación en README

Sección dedicada explicando:
- Que los hooks ejecutan código arbitrario con los mismos privilegios que el builder.
- Contexto de ejecución de cada hook (host vs chroot).
- Variables de entorno disponibles.
- Ejemplos prácticos (hook para Telegram/Slack, hook para firmar APK, hook para generar /etc/subuid dinámicamente).
- Advertencia de seguridad: tratarlos con el mismo cuidado que scripts del sistema.

---

## 10. Observabilidad en tiempo real

### Problema

Compilación del kernel tarda 45-120 minutos sin output visible. El usuario no sabe si el proceso está vivo. CI systems cancelan jobs sin output por 10+ minutos. Si el build corre sobre SSH, la conexión puede cerrarse por inactividad.

### Solución

Progreso en vivo del kernel, estimaciones de tiempo, monitoreo de disco, detección de proceso colgado, notificación al terminar.

### Progreso del kernel

`make` con `-j` produce líneas como `[42%] Building C object drivers/...`. El builder debe capturar stdout en streaming y parsear estas líneas.

Implementación:
- `Command::stdout(Stdio::piped())` en lugar de `Command::output()`.
- Thread separado con `BufReader` lee línea por línea.
- Estado compartido `Arc<Mutex<KernelBuildProgress>>` con el último porcentaje, última línea, y timestamp del último progreso.
- Thread principal imprime en terminal sin bloquear.
- Todo el output de make va a `info.log` en nivel DEBUG.
- En terminal solo el porcentaje + última línea resumida.

Formato del progreso en terminal interactiva:
```
[3/7] Kernel (build) — compilando...
      Progreso: 42% │████████████░░░░░░░░░░░░│
      Transcurrido: 35m 12s  │  Estimado restante: ~47m
      Último: [42%] Building C object drivers/net/ethernet/...
```

### Modo CI (terminal no-interactiva)

Detectar con `std::io::stdout().is_terminal()`. Si no es terminal, emitir una línea por minuto en lugar de barra animada:

```
[2025-04-17T10:35:00Z] [INFO] Kernel build progress: 42% (35m elapsed)
[2025-04-17T10:36:00Z] [INFO] Kernel build progress: 44% (36m elapsed)
```

Esto previene cancelación por inactividad y produce logs legibles en GitHub Actions.

### Estimación de tiempo restante

El `.state.toml` mantiene un historial de las últimas 5 duraciones de cada fase. Usar la **mediana** (más robusta a outliers que el promedio) como estimación.

Campo adicional en state.toml:
```toml
[history.kernel]
recent_durations_secs = [4784, 4912, 4652, 5100, 4823]
```

Al iniciar una fase nueva, leer el historial y mostrar estimación inicial. Actualizar en tiempo real combinando el tiempo transcurrido con el porcentaje completado.

### Monitoreo de disco

Durante fases largas (kernel, rootfs), thread de fondo calcula el tamaño del workdir cada 60s.

Umbrales:
- Espacio disponible < 2 GiB: warning.
- Espacio disponible < 500 MiB: fallar el build con error claro antes de que las herramientas externas fallen con mensajes crípticos.

Al inicio de Phase 1, verificar espacio disponible y estimar necesario según `kernel.mode` y `image_size_mib`. Si insuficiente, fallar con mensaje específico.

Estimaciones aproximadas:
- Kernel build mode: ~8 GiB (source + build artifacts + chroot).
- Kernel apk/firmware mode: ~2 GiB + image_size.

### Detección de proceso colgado

Watchdog thread durante kernel build:
- Monitorea el timestamp del último progreso detectado.
- Sin avance durante 15 min: warning.
- Sin avance durante 30 min: cancelar build con error que incluya:
  - Último output de make registrado.
  - Uso actual de memoria del sistema (para diagnosticar OOM).
  - Sugerencia de chequear `dmesg` para OOM killer.

### Notificación al terminar

Al terminar (éxito o error):
1. Bell character `\a` a terminal (beep/notificación del SO).
2. Archivo de señal en workdir:
   - `{workdir}/BUILD_COMPLETE` con contenido del mensaje de resultado.
   - `{workdir}/BUILD_FAILED` si falló.
3. Para notificaciones custom (Telegram, Slack, email): el usuario usa hooks `on_success`/`on_failure`.

### Dependencias

- `console` (ya agregada para dry-run): también para `is_terminal()`.
- Para indicatif (progress bar): opcional pero mejora mucho UX. Agregar `indicatif = "0.17"` a Cargo.toml.

---

## 11. Testing del builder

### Problema

El builder genera imágenes que no se pueden testear sin hardware real. Sin tests unitarios/integración, no hay garantías de que un refactor no rompa nada.

### Estrategia en tres niveles

**Unit tests** — sin dependencias externas, ms:
- Parseo de config.toml con configs válidos e inválidos (fixtures).
- Validación de board.toml incluyendo todos los casos de solapamiento.
- Generación de extlinux.conf a partir de templates.
- Cálculo de offsets y verificación de no-overlap.
- Sanitización de URLs.
- Clasificación de códigos HTTP.
- Detección de magic numbers con fixtures pequeños.
- Levenshtein distance.
- Serialización/deserialización de build.lock.
- Invalidación de fases basada en ConfigDiff.
- Cálculo de delays de backoff con seeds fijas (determinismo).
- Parsing de sfdisk --json (fixtures pregenerados).
- Parsing de /lib/apk/db/installed.

**Integration tests** — requieren herramientas del host, segundos/minutos:
- Crear imagen con layout de orangepi5 variant plus y verificar con sfdisk --verify.
- Crear vfat de 32MB, copiar archivos con mcopy, verificar con mdir.
- Crear ext4 de 64MB con mke2fs -d a partir de directorio dummy, verificar con e2fsck -n.
- Escribir en offsets específicos y leer de vuelta.
- Flujo de download + verify con HTTP server local (dependencia de test: `tiny_http`).
- Sistema de estado: create → mark_completed → save → load → verify.

**Smoke tests** — entorno completo, horas, solo en CI:
- Build completo de imagen mínima (packages vacío, kernel en modo firmware con kernel dummy).
- Verificación de que la imagen pasa todas las verificaciones del punto 3.

### Estructura de tests

```
tests/
├── unit/ (en src/ con #[cfg(test)] mod tests)
│   └── (distribuido en cada módulo)
├── integration/
│   ├── image_layout.rs
│   ├── filesystem_ops.rs
│   └── download.rs
├── fixtures/
│   ├── configs/valid.toml, invalid_missing_board.toml, etc.
│   ├── boards/testboard/board.toml
│   ├── dummy_kernel.bin (256 bytes con magic ARM64)
│   ├── dummy_dtb.bin (magic DTB + header)
│   ├── dummy_idbloader.bin (magic RKSD + padding)
│   └── dummy_initramfs.cpio.gz (initramfs mínimo con solo /init)
└── smoke/full_build.rs (#[ignore] por default)
```

### Propiedades de tests unitarios

- **Determinismo:** seeds fijas para cualquier aleatoriedad.
- **Aislamiento:** cada test usa `tempfile::TempDir` propio.
- **Mensajes claros:** `assert_eq!` con contexto mediante `.context()` o mensajes custom.
- **Cobertura de edge cases:** vacío, límites, combinaciones.

### Generación de fixtures binarios

Script `tests/fixtures/generate.sh` que regenera los fixtures desde cero. Se corre manualmente, no en CI. Los fixtures se committean.

### CI pipeline

```yaml
unit-tests:
  cargo test --lib
integration-tests:
  apt install sfdisk e2fsprogs dosfstools mtools cpio
  cargo test --test integration
lint:
  cargo clippy -- -D warnings
  cargo fmt --check
smoke-test: # solo en push a main
  apt install qemu-user-static bwrap sfdisk e2fsprogs dosfstools mtools
  cargo test --test smoke -- --ignored
```

### Dependencias de test

- `tempfile = "3"` para directorios temporales.
- `tiny_http = "0.12"` para HTTP server de tests de download.

---

## 12. Documentación generada por build

### Problema

Después de meses, nadie recuerda qué hay exactamente en una imagen. Sin documentación, auditar requiere montar la imagen.

### Solución

`{output_name}.md` en Markdown generado junto al `.img.xz`. Los datos vienen del `build.lock` y metadata del build.

### Contenido

**Metadata del build:** fecha/hora, builder version, config_hash, tiempo total, hostname de la máquina del build.

**Hardware soportado:** nombre del board, SoC, arch, tabla de hardware con status (viene de `[hardware_status]` del board.toml).

**Kernel:** versión, commit, branch, mode, config fragments, config hash.

**Software:** tabla de paquetes con versiones (del lockfile), separada en base vs extra.

**Configuración:** hostname, timezone, usuario(s), servicios habilitados, interfaces de red.

**Flasheo:** comandos exactos para SD y eMMC con el nombre del archivo real.

**Checksums:** SHA-256 de la imagen comprimida y firma minisign (ver sección 14).

**Firstboot:** qué acciones va a ejecutar el primer arranque (si aplica).

### Campo `[hardware_status]` en board.toml

```toml
[hardware_status]
# "verified" | "untested" | "broken" | "partial"
ethernet = "verified"
nvme = "verified"
emmc = "verified"
sd_card = "verified"
usb3 = "verified"
usb2 = "verified"
hdmi = "untested"
wifi = "untested"
bluetooth = "untested"
gpu = "untested"
npu = "untested"
pcie = "verified"
spi = "verified"
uart_debug = "verified"

notes = """
El WiFi requiere el módulo AP6275P no disponible en Alpine.
La GPU Mali G610 necesita firmware propietario.
El NPU no tiene soporte en el BSP 6.1.
"""
```

Este campo es informativo, no afecta el build.

### Ubicación

```
output/
├── alpine-orangepi5-plus-20250417.img.xz
├── alpine-orangepi5-plus-20250417.img.xz.sha256
├── alpine-orangepi5-plus-20250417.img.xz.minisig
└── alpine-orangepi5-plus-20250417.md
```

El nombre de archivo sigue el patrón `alpine-{board}-{variant}-{date}`. Si el board no tiene variantes, se omite el segmento de variant: `alpine-{board}-{date}`.

### Publicación

Si hay `[publish]` en config, el `.md` se sube como asset adicional al release. Para GitHub Releases, además se usa como cuerpo del release vía la API.

### Comando `index`

```
alpine-sbc-builder index ./output/
```

Escanea `.md` files en el directorio y genera `README.md` con tabla resumen:

```markdown
# Alpine SBC Images

| Board | Variant | Kernel | Alpine | Fecha | SHA-256 |
|-------|---------|--------|--------|-------|---------|
| Orange Pi 5 | plus | 6.1.75 | edge (2025-04-17) | 2025-04-17 | abc123... |
| Orange Pi 5 | base | 6.1.75 | edge (2025-04-15) | 2025-04-15 | def456... |
| Rock 5B | — | 6.1.75 | 3.21 | 2025-04-10 | 789xyz... |
```

---

## 13. Multi-imagen con herencia de configs

### Problema

Mantener 5 configs casi idénticos es tedioso y error-prone.

### Solución

Herencia single-level con reglas de merge explícitas.

### Sintaxis

```toml
# config-orangepi5-plus.toml
extends = "./config-base.toml"   # path relativo al directorio del config

[image]
board = "orangepi5"
variant = "plus"
hostname = "opi5plus-01"
```

### Reglas de merge

- **Listas de strings** (`packages.install`, `services.enable`, `packages.repositories`): hacen **merge** (se suman). Duplicados se eliminan.
- **Todo lo demás** (scalars, tables, structs): hacen **override** (el hijo reemplaza al padre).
- **Excepción: `user.ssh_keys` y `users[].ssh_keys`**: hacen **override** (son identidades, no capacidades). No querés heredar las claves SSH del base en un deploy diferente.

### Profundidad

Single-level solamente. Un config puede tener un padre, pero el padre no puede tener otro padre. Sin loops posibles por diseño.

### Error handling

- Si el path de `extends` no existe: error claro.
- Si hay ciclo (intento de cadena): detectar y error.
- Si el hijo declara un campo que no existe en el padre: OK (se agrega).
- Si el hijo omite un campo requerido que tampoco está en el padre: error de validación.

### Comando `show-effective-config`

```
alpine-sbc-builder show-effective-config --config config-orangepi5-plus.toml
```

Imprime el config después de aplicar herencia, con comentarios indicando la fuente de cada campo:

```toml
[image]
board = "orangepi5"                # config-orangepi5-plus.toml
variant = "plus"                   # config-orangepi5-plus.toml
alpine_version = "edge"            # config-base.toml
hostname = "opi5plus-01"           # config-orangepi5-plus.toml

[packages]
install = [
  "openssh",         # config-base.toml
  "dhcpcd",          # config-base.toml
  "chrony",          # config-base.toml
  "podman",          # config-orangepi5-plus.toml
]
```

Sin side effects, no ejecuta build.

---

## 14. Firma de imágenes con minisign

### Problema

El SHA-256 por sí solo no previene que un atacante reemplace la imagen y el checksum simultáneamente. Los usuarios necesitan verificar autenticidad.

### Solución

Firma con minisign (más simple que GPG, sin complejidad de web of trust). Una sola clave de firma centralizada (vos) con infraestructura para rotación.

### Infraestructura de claves

**Clave privada:** en path configurable via env var `SBC_SIGNING_KEY` o en `~/.config/alpine-sbc-builder/minisign.key`. El builder nunca la commitea ni la incluye en logs.

**Clave pública:** `keys/signing.pub` en el repositorio del proyecto. El builder la lee para verificar imágenes descargadas (comando `verify`).

**Soporte de múltiples claves públicas:** `keys/` puede contener múltiples `.pub` files. Al verificar, el builder acepta si la firma valida contra cualquiera. Permite rotación sin invalidar imágenes viejas.

### Dependencia

- `minisign = "0.7"` crate, o usar el binario `minisign` vía `Command` (más simple, sin dependencia Rust adicional, pero requiere que esté instalado en el host).

Decisión: usar el crate Rust (`minisign-verify` para verificación, `minisign` para firma si está en crates.io). Esto evita depender del binario externo y permite firmar sin interacción TTY.

### Generación de firma

Al final de Phase 6 (después de comprimir), antes de Phase 7 (publish):

1. Leer la clave privada desde `SBC_SIGNING_KEY` o path default.
2. Si no existe, emitir warning y skip. El build NO falla por falta de firma (permite builds locales de dev sin firma).
3. Firmar `{output}.img.xz` → `{output}.img.xz.minisig`.
4. Incluir timestamp y comentario en la firma: `trusted comment: alpine-sbc-builder v0.1.0 | board=orangepi5 | variant=plus | kernel=6.1.75 | date=2025-04-17`.

### Publicación

Cuando hay `[publish]`, incluir `.minisig` como asset junto con el `.img.xz` y `.sha256`.

### Comando `verify`

```
alpine-sbc-builder verify alpine-orangepi5-plus-20250417.img.xz
```

Verifica:
1. El `.minisig` existe junto al archivo.
2. Usa las claves públicas en `keys/` del proyecto o en path configurado.
3. Imprime el resultado con el trusted comment si verifica.
4. Sale con exit code 0 si válido, 1 si no.

### Configuración en config.toml

```toml
[signing]
enabled = true              # default: true si existe la clave
key_env = "SBC_SIGNING_KEY"  # env var que contiene el path a la clave
# O:
# key_path = "~/.config/alpine-sbc-builder/minisign.key"

# Contraseña de la clave privada (si la clave está cifrada)
# Nunca poner la contraseña aquí — usar env var
password_env = "SBC_SIGNING_PASSWORD"
```

### Documentación en README

- Cómo generar una keypair con minisign.
- Cómo rotar claves (agregar nueva pub, mantener vieja para verificar imágenes existentes).
- Cómo verificar una imagen descargada.
- Cómo interpretar el trusted comment.

---

## 15. Hardening de seguridad del sistema base

### Problema

El sistema generado por el builder actualmente tiene configuraciones default de Alpine + paquetes instalados. No está endurecido. Para un servidor expuesto (aunque sea en red local) necesita configuraciones razonables de seguridad por defecto.

### SSH hardening

Por default, el builder genera `/etc/ssh/sshd_config` custom con:

```
# Generado por alpine-sbc-builder — configuración endurecida
PermitRootLogin no
PasswordAuthentication {auto}      # no si ssh_keys está definido
ChallengeResponseAuthentication no
UsePAM no
PermitEmptyPasswords no
MaxAuthTries 3
LoginGraceTime 30
ClientAliveInterval 300
ClientAliveCountMax 2
AllowUsers {lista de users con ssh_keys}
Protocol 2
X11Forwarding no
AllowAgentForwarding no
AllowTcpForwarding no
PrintMotd no
```

Configurable:

```toml
[security.ssh]
disable_password_auth = true      # default: true si hay ssh_keys
permit_root_login = false          # default: false
allowed_users = []                 # default: solo los users con ssh_keys
max_auth_tries = 3
login_grace_time_secs = 30
client_alive_interval_secs = 300
allow_tcp_forwarding = false
allow_agent_forwarding = false
x11_forwarding = false
```

### `doas` hardening

Por default sin `persist`:
```
permit :wheel
```

Configurable:

```toml
[sudo]
use_doas = true
require_password = true
persist = false   # true = permit persist :wheel (caché de auth)
```

### Kernel hardening via sysctl

El builder genera `/etc/sysctl.d/99-sbc-builder-security.conf`:

```
# Ocultar información del kernel
kernel.dmesg_restrict = 1
kernel.kptr_restrict = 2

# Protección contra IP spoofing
net.ipv4.conf.all.rp_filter = 1
net.ipv4.conf.default.rp_filter = 1

# No aceptar redirects (defensa contra MITM local)
net.ipv4.conf.all.accept_redirects = 0
net.ipv4.conf.default.accept_redirects = 0
net.ipv6.conf.all.accept_redirects = 0
net.ipv6.conf.default.accept_redirects = 0

# No enviar redirects (no somos router)
net.ipv4.conf.all.send_redirects = 0
net.ipv4.conf.default.send_redirects = 0

# ASLR máximo
kernel.randomize_va_space = 2

# Protección contra TIME_WAIT assassination
net.ipv4.tcp_rfc1337 = 1

# SYN flood protection
net.ipv4.tcp_syncookies = 1

# Ignorar broadcasts ICMP
net.ipv4.icmp_echo_ignore_broadcasts = 1
net.ipv4.icmp_ignore_bogus_error_responses = 1
```

Configurable:

```toml
[security.sysctl]
enabled = true
# Custom extra sysctls — se agregan a los defaults
extra = {
    "net.core.somaxconn" = "1024",
}
# Sysctls a deshabilitar (si el usuario necesita overridear alguno)
disable = []
```

### Archivos adicionales de seguridad

El builder instala también:

- `/etc/issue` y `/etc/issue.net` con mensaje indicando que es un sistema privado (evita login interactivo casual).
- `/etc/motd` con información básica del sistema (hostname, kernel, board).
- `/etc/login.defs` con valores de seguridad: `UMASK 027`, `PASS_MAX_DAYS 90` (configurable).

### Firewall nftables

Instalar `nftables` por default (ya está en la lista). Generar `/etc/nftables.nft` básico:

```
#!/usr/sbin/nft -f
flush ruleset

table inet filter {
    chain input {
        type filter hook input priority 0; policy drop;

        ct state invalid drop
        ct state {established, related} accept

        iif lo accept

        # SSH (puerto configurable)
        tcp dport 22 accept

        # ICMP (ping)
        ip protocol icmp accept
        ip6 nexthdr ipv6-icmp accept

        counter drop
    }

    chain forward {
        type filter hook forward priority 0; policy drop;
        # Para containers — se modificará según necesidad
    }

    chain output {
        type filter hook output priority 0; policy accept;
    }
}
```

Configurable:

```toml
[security.firewall]
enabled = true
ssh_port = 22
additional_tcp_ports = []    # [80, 443] etc
additional_udp_ports = []
allow_ping = true
```

Habilitar el servicio `nftables` via OpenRC.

---

## 16. Soporte Podman rootless completo

### Problema

Podman rootless requiere features específicas del kernel + configuración de usuario + paquetes adicionales + sysctls específicos. Sin esto, falla con mensajes crípticos.

### Features del kernel obligatorios

Validar post-compilación del kernel (leyendo el `.config` final):

```
CONFIG_USER_NS=y                # Namespaces de usuario (obligatorio rootless)
CONFIG_CGROUP_V2=y              # cgroups v2
CONFIG_CGROUP_BPF=y             # para crun
CONFIG_OVERLAY_FS=m             # storage driver overlay2
CONFIG_VETH=m                   # networking
CONFIG_NET_NS=y                 # network namespaces
CONFIG_PID_NS=y
CONFIG_UTS_NS=y
CONFIG_IPC_NS=y
CONFIG_SECCOMP=y                # perfiles seccomp
CONFIG_SECCOMP_FILTER=y
CONFIG_NETFILTER=y              # iptables/nftables en containers
CONFIG_NF_TABLES=m
CONFIG_BRIDGE=m                 # network bridge
CONFIG_BRIDGE_NETFILTER=m
```

Si alguno falta post-compilación, fallar con mensaje claro indicando qué feature falta y en qué config fragment agregarlo.

### Paquetes requeridos

El builder agrega automáticamente si `packages.install` contiene `podman`:

- `podman` (ya pedido por el usuario)
- `fuse-overlayfs` (fallback cuando overlayfs nativo no funciona rootless)
- `slirp4netns` (networking rootless — siempre como fallback)
- `pasta` (networking rootless moderno — si está disponible en el repo Alpine)
- `crun` (runtime OCI liviano, default de Podman en Alpine)
- `uidmap` o `shadow-uidmap` (para newuidmap/newgidmap)

Verificación en Phase 5: si el usuario pidió `podman` pero `fuse-overlayfs` o `slirp4netns` no están disponibles → warning claro.

### Configuración de subuid/subgid

Para cada usuario en `[[users]]` (ver sección 18), el builder agrega a `/etc/subuid` y `/etc/subgid`:

```
{username}:100000:65536   # rango en /etc/subuid
{username}:100000:65536   # mismo rango en /etc/subgid
```

Si hay múltiples usuarios, asignar rangos no solapados:
- user1: 100000-165535
- user2: 165536-231071
- etc.

### Sysctls específicos para containers

El builder genera `/etc/sysctl.d/99-sbc-builder-containers.conf`:

```
# Networking para containers
net.ipv4.ip_forward = 1
net.ipv6.conf.all.forwarding = 1

# Namespaces de usuario suficientes para containers rootless
user.max_user_namespaces = 15000
user.max_net_namespaces = 15000
user.max_pid_namespaces = 15000
user.max_mnt_namespaces = 15000

# Para Podman con muchos containers
fs.inotify.max_user_instances = 8192
fs.inotify.max_user_watches = 524288
```

### Configuración de Podman

`/etc/containers/containers.conf` con defaults razonables:

```
[engine]
cgroup_manager = "cgroupfs"     # En vez de systemd (Alpine usa OpenRC)
events_logger = "file"
runtime = "crun"

[network]
default_network = "podman"
network_backend = "netavark"    # Si está disponible, sino "cni"
```

`/etc/containers/storage.conf`:

```
[storage]
driver = "overlay"
runroot = "/run/containers/storage"
graphroot = "/var/lib/containers/storage"

[storage.options.overlay]
# Intentar overlayfs nativo, fallback a fuse-overlayfs
mount_program = "/usr/bin/fuse-overlayfs"
```

Para usuarios rootless, el builder crea `/home/{user}/.config/containers/` con configs apropiados para el usuario.

### Validación en health check (ver sección 17)

Dentro del chroot, ejecutar como el usuario configurado:
```
podman --log-level=error info
```

Verificar que no hay errores. Detecta problemas de configuración temprano.

---

## 17. Health checks semánticos

### Problema

Verificar que los archivos existen no garantiza que los servicios funcionan. Necesitamos verificaciones semánticas.

### Implementación

Al final de Phase 5, antes de Phase 6, el builder ejecuta dentro del chroot una serie de validaciones semánticas:

**SSH config válido:**
```
sshd -t -f /etc/ssh/sshd_config
```
Exit code 0 = OK.

**Servicios OpenRC configurados correctamente:**
```
rc-update show default
```
Comparar output contra `services.enable` del config. Reportar servicios solicitados pero no habilitados.

**doas config válido:**
```
doas -C /etc/doas.d/wheel.conf
```
Verificar sintaxis.

**Usuarios existen:**
```
getent passwd {username}
getent group wheel
```
Para cada usuario en `[[users]]`.

**Podman rootless funcional** (si podman instalado):
```
su {primary_user} -c "podman --log-level=error info"
```
Debe retornar sin errores. Específicamente validar:
- Que detecta cgroup v2.
- Que `subuid`/`subgid` están configurados.
- Que `slirp4netns` o `pasta` están disponibles.

**Kernel modules críticos presentes:**
```
ls /lib/modules/{kernel_version}/kernel/fs/ext4/ext4.ko*
ls /lib/modules/{kernel_version}/kernel/fs/overlayfs/overlay.ko*
```

**Firewall config válido:**
```
nft -c -f /etc/nftables.nft
```

**Todas las claves SSH instaladas:**
```
for user in {users}; do
    test -f /home/$user/.ssh/authorized_keys
    test $(wc -l < /home/$user/.ssh/authorized_keys) -gt 0
done
```

### Comportamiento

Cada check que falla agrega un error al reporte. Al final, si hay errores, build falla antes de Phase 6.

Warnings (no fatales):
- Servicio habilitado que no tiene su paquete correspondiente instalado.
- Usuario en wheel pero sin claves SSH (si hay SSH configurado con disable_password_auth).

---

## 18. Múltiples usuarios

### Problema

Un config con un solo usuario no cubre casos reales (admin + deploy + monitoring).

### Schema

Cambiar de `[user]` single a `[[users]]` array:

```toml
[[users]]
name = "admin"
password_hash = "$6$..."
groups = ["wheel", "audio", "video", "netdev"]
shell = "/bin/ash"
ssh_keys = ["ssh-ed25519 AAAA... admin@workstation"]
primary = true              # recibe doas, subuid rango 1

[[users]]
name = "deploy"
password_hash = "$6$..."
groups = ["netdev"]
shell = "/bin/ash"
ssh_keys = ["ssh-ed25519 AAAA... deploy@ci"]
primary = false
```

### Reglas

- Debe haber al menos un usuario.
- Exactamente uno puede tener `primary = true`. Si ninguno lo tiene, el primero es primario implícitamente.
- Solo el primary user recibe `permit :wheel` en doas.
- Otros usuarios en `wheel` quedan con acceso a doas pero el builder emite warning.
- Nombres de usuario únicos (validación).
- UIDs asignados automáticamente por adduser. subuid asignado secuencialmente (100000, 165536, 231072...).

### Compatibilidad hacia atrás

Si el config tiene `[user]` (singular) en lugar de `[[users]]`, el builder lo acepta como un array de un solo elemento con `primary = true`. Warning indicando que el formato es legacy.

### Creación en Phase 5

Por cada usuario, en orden:
1. `adduser -D -s {shell} {name}`
2. `echo "{name}:{hash}" | chpasswd -e` (via stdin, nunca argumento)
3. Para cada grupo: `addgroup {name} {group}`
4. Crear `/home/{name}/.ssh/` con perms 700.
5. Escribir `authorized_keys` con perms 600.
6. `chown -R {name}:{name} /home/{name}/.ssh/`
7. Agregar a `/etc/subuid` y `/etc/subgid`.

Solo para el primary:
8. Configurar doas con `permit persist :wheel` (o sin persist según `sudo.persist`).

---

## 19. Firstboot con regeneración de claves SSH

### Problema

Si todas las imágenes flasheadas desde el mismo `.img` tienen las mismas claves SSH host, es un desastre de seguridad. El rootfs debe expandirse al tamaño del disco. El machine-id debe ser único.

### Solución

Script de firstboot instalado en el rootfs, ejecutado por un servicio OpenRC que se auto-deshabilita después del primer run exitoso.

### Configuración

```toml
[firstboot]
enabled = true
expand_rootfs = true
regenerate_ssh_host_keys = true
regenerate_machine_id = true
hostname_from_mac = false       # si true, usa `sbc-{mac_last_6_chars}`
run_hooks = ["./firstboot/setup-network.sh"]
```

### Archivos instalados por el builder

En Phase 5, el builder instala en el rootfs:

**`/etc/init.d/firstboot`** (OpenRC service):
```sh
#!/sbin/openrc-run
description="Run first-boot tasks"

depend() {
    before sshd
    after networking
}

start() {
    if [ -f /var/lib/sbc-builder/firstboot-done ]; then
        ebegin "firstboot already ran, skipping"
        eend 0
        return 0
    fi

    ebegin "Running first-boot tasks"
    /usr/local/sbin/firstboot.sh
    local rc=$?

    if [ $rc -eq 0 ]; then
        mkdir -p /var/lib/sbc-builder
        touch /var/lib/sbc-builder/firstboot-done
        rc-update del firstboot default
        eend 0 "firstboot completed successfully"
    else
        eend $rc "firstboot failed with exit code $rc"
    fi
}
```

**`/usr/local/sbin/firstboot.sh`** (script generado según config):
```sh
#!/bin/sh
set -e

LOG=/var/log/firstboot.log
exec >> $LOG 2>&1
echo "=== firstboot run started at $(date -Iseconds) ==="

# {{ if expand_rootfs }}
echo "Expanding rootfs..."
ROOT_DEV=$(findmnt -n -o SOURCE /)
ROOT_DISK=$(lsblk -no PKNAME "$ROOT_DEV")
ROOT_PART=$(lsblk -no NAME "$ROOT_DEV" | head -1)
# Usa parted o sfdisk para expandir la partición al final del disco
# Luego resize2fs /
sfdisk -d /dev/$ROOT_DISK | \
    sed "/^\/dev\/${ROOT_PART}/s/size=[^,]*,//" | \
    sfdisk /dev/$ROOT_DISK --force
resize2fs "$ROOT_DEV"
# {{ endif }}

# {{ if regenerate_ssh_host_keys }}
echo "Regenerating SSH host keys..."
rm -f /etc/ssh/ssh_host_*
ssh-keygen -A
# {{ endif }}

# {{ if regenerate_machine_id }}
echo "Regenerating machine-id..."
rm -f /etc/machine-id /var/lib/dbus/machine-id
dbus-uuidgen --ensure=/etc/machine-id
ln -sf /etc/machine-id /var/lib/dbus/machine-id
# {{ endif }}

# {{ if hostname_from_mac }}
echo "Setting hostname from MAC address..."
MAC=$(cat /sys/class/net/eth0/address | tr -d ':' | tail -c 7)
HOSTNAME="sbc-${MAC}"
echo "$HOSTNAME" > /etc/hostname
hostname "$HOSTNAME"
sed -i "s/^127.0.1.1.*/127.0.1.1\t$HOSTNAME/" /etc/hosts
# {{ endif }}

# {{ for hook in run_hooks }}
echo "Running hook: {{ hook_name }}"
/usr/local/sbin/firstboot-hooks/{{ hook_name }}
# {{ endfor }}

echo "=== firstboot completed at $(date -Iseconds) ==="
```

**`/usr/local/sbin/firstboot-hooks/`**: directorio con los scripts copiados desde `firstboot.run_hooks` del config.

### Habilitación

El servicio `firstboot` se agrega a `services.enable` automáticamente si `firstboot.enabled = true`.

### Visibilidad para el usuario

El usuario tiene acceso a display/serial. El firstboot imprime mensajes a la consola (`ebegin`/`eend` de OpenRC). Si algo falla, el usuario lo ve en pantalla.

El log completo queda en `/var/log/firstboot.log` para debugging post-boot.

### Auto-deshabilitación

Después de completarse exitosamente:
1. Crea `/var/lib/sbc-builder/firstboot-done` (sentinela).
2. `rc-update del firstboot default` (se quita del runlevel).
3. En boots posteriores, si alguien lo ejecuta manualmente, detecta la sentinela y no hace nada.

Si falla, el servicio permanece habilitado y se reintenta en el siguiente boot.

---

## 20. Modo `flash` integrado

### Problema

Usuarios nuevos cometen errores con `dd`. Mejorar la UX de flasheo.

### Comando

```
alpine-sbc-builder flash --image PATH --device /dev/sdX
```

Si se invoca sin argumentos, mostrar ayuda con los pasos que haría.

### Flujo

**1. Detección y confirmación:**
```
Board:   Orange Pi 5 Plus (detectado desde {image}.md si existe)
Image:   alpine-orangepi5-plus-20250417.img.xz (2.1 GiB compressed)
Device:  /dev/sdb (Samsung Flash Drive, 32 GiB)

WARNING: This will ERASE ALL DATA on /dev/sdb.
Type the device name to confirm: _
```

El usuario debe escribir exactamente `/dev/sdb`.

**2. Verificaciones de seguridad (antes de escribir):**

- `/dev/sdb` existe.
- `/dev/sdb` es un dispositivo de bloque.
- `/sys/block/sdb/removable` == `1` (es removible). Si no, requerir `--force-not-removable` para proceder.
- Ninguna partición de `/dev/sdb` está montada. Usar `lsblk -no MOUNTPOINT /dev/sdb`. Si hay algo montado, fallar con mensaje indicando qué desmontar.
- Verificar el checksum del `.img.xz` contra el `.sha256` si existe.
- Verificar la firma minisign contra el `.minisig` si existe. Warn si no existe, no fallar.

**3. Flasheo:**

Decomprimir al vuelo y escribir:
```
xzcat {image}.xz | dd of=/dev/sdX bs=4M status=progress conv=fsync
```

El builder muestra su propio progress bar basándose en el tamaño descomprimido conocido (del `.md` o estimando).

```
Flashing... ████████████░░░░░░ 67% (1.4 GiB / 2.1 GiB) — 45 MB/s — ~15s remaining
```

**4. Verificación post-flasheo (read-back):**

- Leer los primeros N bytes del dispositivo y del `.img` descomprimido.
- Comparar. Si difieren, error (flasheo corrupto).
- Verificar magic del U-Boot en el offset esperado.
- Verificar la tabla de particiones con `sfdisk -l /dev/sdX`.

**5. Post:**
```
Syncing... done.
Flash complete. Safely remove /dev/sdX.
Next steps:
  1. Insert the SD card into your Orange Pi 5 Plus.
  2. Connect the serial console at ttyS2, 1500000 baud.
  3. Power on the board.
  4. First boot will take ~30 seconds (SSH keys generation).
  5. Find the IP address via your router's DHCP leases or by using the serial console.
```

### Permisos

Escribir a `/dev/sdX` requiere root. El builder detecta esto y:
- Si corre como root: procede.
- Si no: ejecuta via `doas`/`sudo` solo el `dd` command, no todo el builder. Mensaje claro: "Flashing requires root. Prompting for sudo...".

### Opción `--verify-only`

```
alpine-sbc-builder flash --image PATH --device /dev/sdX --verify-only
```

Solo lee del dispositivo y compara contra la imagen. Útil para verificar una SD ya flasheada sin reflashear.

### Dependencias del host adicionales

- `xzcat` (xz-utils, probablemente ya instalado).
- `lsblk` (util-linux, ya instalado).

---

## 21. CVE tracking (reporte)

### Problema

Sin visibilidad de CVEs, el usuario tiene que revisar manualmente si los paquetes de la imagen tienen vulnerabilidades conocidas.

### Solución (reportar, no bloquear)

Después de Phase 6, antes de Phase 7, el builder:

1. Lee la lista de paquetes instalados del `build.lock`.
2. Descarga el feed de Alpine Security Advisories según la versión de Alpine usada:
   - Edge: `https://secdb.alpinelinux.org/edge/main.json` y `community.json`.
   - Versión estable: `https://secdb.alpinelinux.org/v{version}/main.json` y `community.json`.
3. Para cada paquete instalado, busca si hay advisories con versiones afectadas que incluyen la versión instalada.
4. Genera reporte en el `.md` de documentación y como output separado `.cve-report.md`.

### Formato del reporte

```markdown
## Security Advisories

**Status:** 3 unfixed CVE(s) found in installed packages.

| Package | Version | CVE | Severity | Fixed in |
|---------|---------|-----|----------|----------|
| openssh | 9.7p1-r4 | CVE-2024-XXXXX | HIGH | 9.8p1-r0 |
| busybox | 1.36.1-r29 | CVE-2024-YYYYY | MEDIUM | 1.37.0-r0 |
| ...     | ...     | ...  | ... | ... |

### Recommendations

- openssh: Update to 9.8p1-r0 or later.
  Run `apk upgrade openssh` on a running system, or rebuild the image.

Full Alpine SecDB: https://secdb.alpinelinux.org/
```

### Comando standalone

```
alpine-sbc-builder check-cves --lockfile build.lock --alpine-version edge
```

Útil para correr en cron job y recibir alertas sin hacer un build. `--alpine-version` acepta `edge` o números de versión estable como `3.21`. Si se omite, se lee del `build.lock`.

Para Alpine edge, el feed de security advisories es `https://secdb.alpinelinux.org/edge/main.json` y `community.json`. Para versiones estables, la URL usa `v{version}` en el path.

### Configuración

```toml
[cve_check]
enabled = true                # default: true
fail_on_critical = false      # default: false (solo reportar)
```

Si `fail_on_critical = true`, el build falla si hay CVEs de severidad CRITICAL sin fixed version disponible. El usuario puede querer esto en CI pero no localmente.

### Dependencias

- `serde_json` (ya agregada).
- HTTP client para descargar el feed. Usar `curl` como ya hacemos, o `reqwest` si ya está.

---

## 22. Sistema de variantes de boards

### Problema

Muchos boards con el mismo SoC tienen periféricos y DTBs distintos. Tratarlos como boards completamente separados duplica configuración común (kernel source, arch, boot flow, partition scheme). Tratarlos como un solo board ignora diferencias críticas de hardware (el Orange Pi 5 usa RK3588**S** con DTB `rk3588s-orangepi-5.dts`, el Orange Pi 5 Plus usa RK3588 sin sufijo S con DTB `rk3588-orangepi-5-plus.dts`, y sus defconfigs de U-Boot son distintos).

### Solución

Cada board puede opcionalmente declarar variantes. Estructura de directorio:

```
boards/
└── orangepi5/
    ├── board.toml                    # Config común a todas las variantes
    ├── variants/
    │   ├── base.toml                 # Orange Pi 5 (RK3588S)
    │   ├── b.toml                    # Orange Pi 5B (RK3588S con WiFi/BT AP6275P)
    │   ├── plus.toml                 # Orange Pi 5 Plus (RK3588)
    │   └── pro.toml                  # Orange Pi 5 Pro (RK3588S)
    ├── kernel.config                 # Fragment común para el SoC family
    └── boot/                         # Archivos de firmware comunes (si los hay)
```

### `board.toml` con variants

El `board.toml` declara lo común. Los campos que difieren por variante se mueven a los `variants/{variant}.toml`:

```toml
# boards/orangepi5/board.toml
[board]
name = "orangepi5"
display_name = "Orange Pi 5 family"
soc_family = "rockchip64"             # NUEVO: family en lugar de soc específico
arch = "aarch64"
# El SoC específico (rk3588 vs rk3588s) va en cada variant.

[kernel]
defconfig = "rockchip_linux_defconfig"
# dts es específico de cada variant.

[boot]
loader = "extlinux"
root_part_label = "rootfs"
# console y extra_cmdline pueden ser común o sobrescribirse por variant.
console = "ttyS2,1500000"
extra_cmdline = "earlycon=uart8250,mmio32,0xfeb50000 console=ttyFIQ0"

[partitions]
# El layout es el mismo para toda la family RK3588/RK3588S.
scheme = "gpt"
uboot_offset_kib = 32
uboot_size_kib = 8160     # hasta antes de u-boot.itb en KiB (8 MiB - 32 KiB)
uboot_itb_offset_kib = 16384
uboot_itb_size_kib = 16384
first_partition_start_kib = 32768

[[partitions.parts]]
label = "boot"
type = "esp"
filesystem = "vfat"
size_mib = 128
mountpoint = "/boot"

[[partitions.parts]]
label = "rootfs"
type = "linux"
filesystem = "ext4"
size_mib = 0
mountpoint = "/"

# Lista de variantes declaradas. El builder verifica que cada archivo exista.
[variants]
available = ["base", "b", "plus", "pro"]
default = "plus"              # variante usada si config.toml no especifica variant
```

### Formato de `variants/{variant}.toml`

Los campos que pueden variar por variant:

```toml
# boards/orangepi5/variants/plus.toml
[variant]
name = "plus"
display_name = "Orange Pi 5 Plus"
soc = "rk3588"                 # rk3588 vs rk3588s

[kernel]
dts = "rk3588-orangepi-5-plus"

[uboot]
# Defconfig del U-Boot para esta variante específica
defconfig = "orangepi-5-plus-rk3588_defconfig"

# Archivos de firmware adicionales específicos del variant
# (se buscan en boards/{board}/variants/{variant}_boot/ además de boards/{board}/boot/)
[firmware]
boot_files = []
spi_flash = true
emmc_boot = true

# Estado del hardware por variant (reemplaza hardware_status del board.toml)
[hardware_status]
ethernet = "verified"
nvme = "verified"
emmc = "verified"
# ...
```

### Boards sin variantes

Si un board no tiene variantes, simplemente no tiene `variants/` directory. En ese caso el `board.toml` tiene todos los campos sin partición, tal como antes. El builder detecta esto por la ausencia del directorio y no requiere el campo `variant` en `config.toml`.

### Campos que siempre pueden aparecer en variant.toml

Cualquier campo del `board.toml` original puede aparecer en el `variant.toml`. Las reglas de merge al cargar un board con variant son:

- `variant.toml` hace **override** de cualquier campo del `board.toml`.
- `partitions.parts` y `firmware.boot_files` (listas): el variant **reemplaza completamente** si las declara. No hay merge (un variant puede necesitar un layout diferente completamente).
- El variant no puede redefinir `board.name` ni `board.soc_family`.

### Config.toml con variants

```toml
[image]
board = "orangepi5"
variant = "plus"             # NUEVO: obligatorio si el board tiene variants declaradas
# ...
```

Validación en Phase 1:
- Si el board tiene `[variants]` declaradas: `config.toml` DEBE especificar `variant`. Error si falta.
- Si `variant` no está en `[variants.available]`: error con lista de variantes válidas.
- Si el board NO tiene variants: `config.toml` NO debe tener `variant`. Warning si lo tiene (se ignora).

### Carga de la configuración efectiva

El builder implementa una función `load_board_config(board_name, variant_name)` que:

1. Carga `boards/{board}/board.toml`.
2. Si el board tiene variants declaradas y se pasó `variant_name`, carga `boards/{board}/variants/{variant_name}.toml`.
3. Aplica merge según las reglas arriba.
4. Retorna una `EffectiveBoardConfig` que las fases consumen. Las fases no saben si el config viene de un board sin variants o de un board + variant — solo ven la config efectiva.

### Impacto en otras secciones

**Estado persistente (sección 1):** el `config_hash` debe incluir el `variant.toml` si se usó variant. El state.toml registra `variant` además de `board`.

**build.lock (sección 6):** registra `variant` en `[meta]`.

**Validación (sección 7):** las validaciones se aplican a la config efectiva (después del merge). Los mensajes de error deben indicar claramente si un campo viene del `board.toml` o del `variant.toml` (usar tracking de origen durante el merge).

**Documentación generada (sección 12):** el `.md` menciona explícitamente el variant usado. `[hardware_status]` del variant, no del board.

**Nombre del output:** `alpine-{board}-{variant}-{date}.img.xz` cuando hay variant, `alpine-{board}-{date}.img.xz` si no.

### Migración para boards existentes

El builder debe mantener compatibilidad hacia atrás: un `board.toml` sin declaración de variants sigue funcionando sin cambios. La migración a variants es opcional — solo se hace cuando tiene sentido (múltiples variantes del mismo SoC family).

---

## 23. Sistema de información de kernels de Armbian

### Problema

El usuario tiene que saber qué branches del kernel de Armbian existen, cuál versión del kernel tienen, qué SoCs soportan, y cuál es el commit actual — todo para llenar correctamente `config.toml`. Esta información es tediosa de obtener manualmente y cambia con el tiempo.

### Solución

Comando `retrieve-kernel-information` que mantiene `kernel-info.json` — un archivo committeado en el repositorio del proyecto que el maintainer actualiza periódicamente. Los usuarios finales consumen este archivo simplemente referenciando el nombre de la family en `config.toml` (ej: `family = "rockchip64-current"`).

### Arquitectura de la fuente de datos

El comando obtiene información de dos fuentes:

**Fuente primaria — repositorio `armbian/build`:** Armbian define cada kernel family en `config/sources/families/*.conf`. Cada `.conf` declara:
- `KERNELSOURCE` (URL del repo git del kernel)
- `KERNELBRANCH` (branch del kernel, típicamente formato `branch:rk-6.1-rkr4`)
- `KERNELPATCHDIR` (directorio de patches)
- `ARCH` (arm64, armhf, riscv64)
- `BOARDFAMILY` u otros metadatos que correlacionan con boards.

Los boards están en `config/boards/*.conf` y `*.csc` (Community Supported Config). Cada archivo declara `BOARDFAMILY` que mapea a una family.

**Fuente secundaria — repos de kernel directamente:** una vez conocida la URL del kernel source, `git ls-remote` obtiene el commit HEAD de la branch configurada. Para obtener la versión del kernel sin clonar el repo, descargar solo el `Makefile` desde `raw.githubusercontent.com/{repo}/{commit}/Makefile` y parsear las primeras líneas (`VERSION`, `PATCHLEVEL`, `SUBLEVEL`, `EXTRAVERSION`).

### Evitar clonar repos

**Para leer archivos de armbian/build:** usar `raw.githubusercontent.com/armbian/build/main/{path}` que devuelve el contenido sin metadata, sin rate limiting agresivo de la API de GitHub. Una sola request por archivo.

**Para descubrir qué archivos existen:** descargar el tarball del repo `armbian/build` (`https://github.com/armbian/build/archive/main.tar.gz`). Es mucho más liviano que un clone (sin historial, ~50 MB vs >1 GB). Extraer solo los directorios `config/sources/families/` y `config/boards/` y `config/boards/*.csc`.

**Para obtener commit HEAD de kernels:** `git ls-remote {url} refs/heads/{branch}`. Es eficiente (sin descargar objetos) y no requiere clonar.

**Para obtener versión del kernel:** `curl -L https://raw.githubusercontent.com/{owner}/{repo}/{commit}/Makefile` y parsear las primeras 5 líneas. El Makefile raíz del kernel siempre tiene las líneas `VERSION = X`, `PATCHLEVEL = Y`, `SUBLEVEL = Z`, `EXTRAVERSION = `, `NAME = ...`.

### Estructura del `kernel-info.json`

```json
{
  "schema_version": 1,
  "metadata": {
    "first_retrieved": "2025-04-17T12:00:00Z",
    "last_retrieved": "2025-04-17T12:00:00Z",
    "armbian_build_commit": "a1b2c3d4...",
    "sources_checked": [
      "https://raw.githubusercontent.com/armbian/build/main/config/sources/families/",
      "https://raw.githubusercontent.com/armbian/build/main/config/boards/"
    ]
  },
  "kernel_families": {
    "rockchip64-current": {
      "name": "rockchip64-current",
      "description": "Current kernel for Rockchip64 family",
      "source_url": "https://github.com/armbian/linux-rockchip.git",
      "branch": "rk-6.1-rkr4",
      "head_commit": "a3f9c12d8e1b4567890abcdef1234567890abcd",
      "kernel_version": "6.1.75",
      "kernel_version_components": {
        "major": 6,
        "minor": 1,
        "patch": 75,
        "extraversion": ""
      },
      "arch": "arm64",
      "patches_dir": "patch/kernel/archive/rockchip64-6.1",
      "first_seen": "2025-03-10T08:30:00Z",
      "last_seen": "2025-04-17T12:00:00Z",
      "last_upstream_update": "2025-04-15T10:22:00Z",
      "supported_socs": ["rk3588", "rk3588s", "rk3566", "rk3568", "rk3328"],
      "compatible_boards": [
        "orangepi5",
        "orangepi5b",
        "orangepi5plus",
        "rock-5b",
        "nanopct6"
      ],
      "status": "active"
    },
    "rockchip64-edge": {
      "name": "rockchip64-edge",
      "description": "Edge (bleeding-edge) kernel for Rockchip64",
      "source_url": "https://github.com/armbian/linux-rockchip.git",
      "branch": "rk-6.12-rkr1",
      "head_commit": "b7f1234567890abcdef1234567890abcdef12345",
      "kernel_version": "6.12.3",
      "kernel_version_components": {
        "major": 6,
        "minor": 12,
        "patch": 3,
        "extraversion": ""
      },
      "arch": "arm64",
      "first_seen": "2025-04-01T09:15:00Z",
      "last_seen": "2025-04-17T12:00:00Z",
      "supported_socs": ["rk3588", "rk3588s", "rk3566", "rk3568"],
      "compatible_boards": ["orangepi5", "orangepi5plus", "rock-5b"],
      "status": "active"
    },
    "rockchip64-legacy": {
      "name": "rockchip64-legacy",
      "source_url": "https://github.com/armbian/linux-rockchip.git",
      "branch": "rk-5.10-rkr6",
      "head_commit": "789abc12...",
      "kernel_version": "5.10.160",
      "arch": "arm64",
      "first_seen": "2023-11-01T00:00:00Z",
      "last_seen": "2025-04-17T12:00:00Z",
      "supported_socs": ["rk3588", "rk3588s", "rk3566", "rk3568", "rk3328"],
      "compatible_boards": ["orangepi5", "orangepi5plus"],
      "status": "active"
    }
  },
  "boards_to_families": {
    "orangepi5plus": {
      "armbian_board_name": "orangepi5-plus",
      "family": "rockchip64-current",
      "csc_level": "standard",
      "last_verified": "2025-04-17T12:00:00Z"
    },
    "orangepi5": {
      "armbian_board_name": "orangepi5",
      "family": "rockchip64-current",
      "csc_level": "standard",
      "last_verified": "2025-04-17T12:00:00Z"
    }
  },
  "history": [
    {
      "retrieved_at": "2025-04-10T12:00:00Z",
      "changes": {
        "rockchip64-current": {
          "type": "updated",
          "old_commit": "z9y8x7w6...",
          "new_commit": "a3f9c12d...",
          "old_version": "6.1.72",
          "new_version": "6.1.75"
        }
      }
    },
    {
      "retrieved_at": "2025-04-17T12:00:00Z",
      "changes": {}
    }
  ]
}
```

### Semántica de campos

- `first_seen`: timestamp del primer retrieve donde la family apareció. Nunca se modifica.
- `last_seen`: timestamp del último retrieve donde la family fue encontrada. Se actualiza cada retrieve.
- `status`:
  - `"active"`: la family existe en el último retrieve.
  - `"deprecated"`: la family ya no aparece en armbian/build pero sigue en el JSON para referencia histórica. Requiere intervención manual del maintainer para marcar.
- `history`: array append-only. Cada retrieve agrega una entrada. Si no hay cambios desde el retrieve anterior, la entrada tiene `changes: {}` pero igual se agrega (marca que el retrieve se ejecutó).

### El comando

```
alpine-sbc-builder retrieve-kernel-information [OPTIONS]

OPTIONS:
  --output PATH         Path al JSON (default: ./kernel-info.json)
  --boards-dir PATH     Dir con los board.toml a considerar (default: ./boards)
  --force               Ignorar caché y re-descargar todo
  --check-only          No modificar el JSON, solo reportar qué cambiaría
  --timeout SECS        Timeout por request HTTP (default: 30)
  --families FAMILY...  Filtrar solo estas families (default: todas compatibles con boards existentes)
  --include-deprecated  Incluir info de families deprecadas
```

### Flujo del comando

1. **Escanear boards existentes:** leer `boards/*/board.toml` (y `boards/*/variants/*.toml` si aplica) para extraer `soc_family` de cada uno. Esto determina qué families de Armbian son relevantes.

2. **Descargar index de families de Armbian:** descargar tarball de `armbian/build` (solo el árbol actual, sin historial). Verificar SHA-256 para detectar problemas de red.

3. **Parsear families:** para cada `.conf` en `config/sources/families/`, extraer:
   - `KERNELSOURCE`, `KERNELBRANCH`, `KERNELPATCHDIR`
   - `ARCH`
   - Nombre de la family (del nombre del archivo sin extensión)

4. **Parsear boards:** para cada `.conf` y `.csc` en `config/boards/`, extraer:
   - `BOARDFAMILY` (relaciona con una family)
   - `BOARD_NAME`, descripción
   - Para cada board que coincida con los boards del proyecto (por nombre o alias), registrar la relación en `boards_to_families`.

5. **Para cada family relevante — git ls-remote:** obtener commit HEAD de `{KERNELSOURCE}` en branch `{KERNELBRANCH}`. Retry con backoff (sección 8).

6. **Para cada family — obtener versión del kernel:** descargar `https://raw.githubusercontent.com/{owner}/{repo}/{commit}/Makefile` (las primeras 2 KB son suficientes). Parsear con regex:
   ```
   VERSION = 6
   PATCHLEVEL = 1
   SUBLEVEL = 75
   EXTRAVERSION = 
   ```
   Construir version string: `{VERSION}.{PATCHLEVEL}.{SUBLEVEL}{EXTRAVERSION}`.

7. **Determinar supported_socs por family:** cruzar con los boards: los boards que tienen `BOARDFAMILY == {family}` dan información de qué SoCs usa esa family. Para boards con múltiples SoCs dentro de la family (ej: el mismo archivo puede mencionar rk3588 y rk3588s), extraer esa info del contenido del `.conf`.

8. **Merge con JSON existente:**
   - Families nuevas: agregar con `first_seen = now`.
   - Families existentes: actualizar `last_seen = now`, `head_commit`, `kernel_version`. Si cambió commit o version, agregar entry a `history` con el diff.
   - Families que estaban y ya no están: mantener pero no actualizar. El maintainer puede marcarlas `deprecated` manualmente.

9. **Escritura atómica:** escribir a `kernel-info.json.tmp` y renombrar. Evita corrupción si el proceso muere.

### Salida del comando

```
Retrieving kernel information from Armbian...

Scanning boards in ./boards/
  ✓ orangepi5 (variants: base, b, plus, pro) — soc_family: rockchip64

Downloading Armbian build tarball (≈50 MB)...
  ✓ armbian/build@main (commit a1b2c3d4, 2025-04-16)

Parsing family definitions...
  ✓ rockchip64-current: rk-6.1-rkr4
  ✓ rockchip64-edge: rk-6.12-rkr1
  ✓ rockchip64-legacy: rk-5.10-rkr6

Fetching latest commits (git ls-remote)...
  ✓ rockchip64-current: a3f9c12d (last: a3f9c12d) — no change
  ✓ rockchip64-edge: b7f12345 (last: z9y8x7w6) — updated
  ✓ rockchip64-legacy: 789abc12 (last: 789abc12) — no change

Fetching kernel versions from Makefiles...
  ✓ rockchip64-current: 6.1.75
  ✓ rockchip64-edge: 6.12.3 (was 6.12.0)
  ✓ rockchip64-legacy: 5.10.160

Correlating boards with families...
  ✓ orangepi5 → rockchip64-current (standard)
  ✓ orangepi5b → rockchip64-current (standard)
  ✓ orangepi5plus → rockchip64-current (standard)

Writing ./kernel-info.json... done.

Summary:
  3 families tracked (0 new)
  1 family updated (rockchip64-edge: 6.12.0 → 6.12.3)
  0 families deprecated
  3 boards mapped to families
```

### Uso en `config.toml`

El usuario puede especificar el kernel de dos formas:

**Opción A — referencia por family (recomendada):**
```toml
[kernel]
mode = "build"
family = "rockchip64-current"

# Opcionales: override de la info del JSON
# Útil si querés pinear a un commit específico más viejo que el actual.
# commit = "a3f9c12d..."
```

El builder resuelve `family` leyendo `kernel-info.json`:
- `source = kernel_families[family].source_url`
- `branch = kernel_families[family].branch`
- `commit = kernel_families[family].head_commit` (si el usuario no especificó `commit`)

**Opción B — especificación explícita (control total):**
```toml
[kernel.build]
source = "https://github.com/armbian/linux-rockchip.git"
branch = "rk-6.1-rkr4"
commit = "a3f9c12d..."
```

No depende del JSON. Útil para testing de branches no registradas en Armbian.

### Validación contra `kernel-info.json`

En Phase 1 (Validate), si `config.toml` usa opción A:
1. Verificar que `kernel-info.json` existe en el proyecto. Si no, error con mensaje sugiriendo `retrieve-kernel-information`.
2. Verificar que `family` está en el JSON. Si no, error listando families disponibles.
3. Verificar que la family soporta el SoC del board elegido. Si no, error listando boards compatibles.
4. Warning si la family tiene `status: "deprecated"`.
5. Warning si `last_retrieved` del JSON tiene más de N días (default: 30). Sugerir correr `retrieve-kernel-information`.

### `board.toml` — campos de compatibilidad con kernels

Cada board puede declarar qué families soporta:

```toml
[kernel_compatibility]
# Nombres de families compatibles (del kernel-info.json)
compatible_families = ["rockchip64-current", "rockchip64-edge", "rockchip64-legacy"]
# Family recomendada por el maintainer del board
recommended_family = "rockchip64-current"
# Familias explícitamente NO recomendadas con razón
not_recommended = {
    "rockchip64-legacy" = "Kernel 5.10 tiene problemas con systemd moderno"
}
```

Esto da al usuario orientación clara al elegir. En Phase 1, el builder valida que la family elegida está en `compatible_families`.

### Dependencias

- `serde_json` (ya agregado).
- Parsing de shell scripts de Armbian (los `.conf` son scripts bash con `VAR=value`). Implementar parser simple en Rust que maneje: `VAR="value"`, `VAR='value'`, `VAR=value`, comentarios `#`, líneas vacías. NO necesita ejecutar el script.
- Para descargar y extraer tarball: `tar` (ya en dependencias del host) + `curl` (ya).

### Integración con `build.lock`

Cuando se usa opción A con family:
- El `build.lock` registra el `family` name en `[kernel]`.
- El commit resuelto se guarda como siempre.
- En modo `--locked`, el builder ignora el `kernel-info.json` y usa los valores del lock. Garantiza reproducibilidad aunque el JSON haya cambiado.

### Actualización de `kernel-info.json`

El archivo se actualiza manualmente por el maintainer del proyecto cuando:
- Sale un kernel nuevo de Armbian y querés que los usuarios lo vean por default.
- Se agrega un board nuevo que usa una family no registrada.
- Armbian hace un cambio grande (renombre de family, nueva family, deprecación).

El maintainer corre `alpine-sbc-builder retrieve-kernel-information`, revisa los cambios, y si están bien, commitea el JSON actualizado con un mensaje de commit descriptivo tipo "Update kernel-info: rockchip64-current 6.1.72 → 6.1.75".

El CI del proyecto puede correr `retrieve-kernel-information --check-only` en PRs para detectar si el JSON está desactualizado, sin modificarlo automáticamente.

---

## 24. Alpine edge como default

### Problema

Edge es rolling release: los paquetes cambian constantemente. Fijar un build a "edge" sin más información hace que cada build potencialmente tenga paquetes distintos, rompiendo reproducibilidad.

### Solución

El campo `alpine_version` acepta:
- `"edge"` (default): usa la rama edge de Alpine.
- Números de versión estable: `"3.21"`, `"3.22"`, etc.

Para edge, la reproducibilidad se logra fijando el **snapshot del APKINDEX** en el momento del build, no solo "edge". El `build.lock` guarda el SHA-256 del APKINDEX de `main` y `community` que se usó.

### Modificaciones al config.toml

```toml
[image]
board = "orangepi5"
variant = "plus"
# Default: "edge". También acepta "3.21", "3.22", etc.
alpine_version = "edge"
hostname = "opi5plus"
# ...
```

### URL del minirootfs según versión

**Edge:** `https://dl-cdn.alpinelinux.org/alpine/edge/releases/aarch64/`. El minirootfs se llama `alpine-minirootfs-{date}-aarch64.tar.gz` donde `{date}` es la fecha del snapshot. El builder debe:
1. Listar el directorio para encontrar el archivo más reciente (HTML parsing del index), o
2. Usar `yyyymmdd` actual y verificar existencia, o
3. Usar el archivo "latest" si existe (verificar).

Implementación recomendada: descargar el archivo `latest-releases.yaml` del directorio que Alpine publica y parsearlo para obtener el nombre del minirootfs actual.

**Versión estable:** `https://dl-cdn.alpinelinux.org/alpine/v{version}/releases/aarch64/alpine-minirootfs-{version}.0-aarch64.tar.gz` (formato conocido con el número de release).

### Snapshot del APKINDEX

Para edge, antes de instalar paquetes dentro del chroot:
1. Descargar `APKINDEX.tar.gz` de `main` y `community` desde `https://dl-cdn.alpinelinux.org/alpine/edge/main/aarch64/APKINDEX.tar.gz` y `.../community/aarch64/APKINDEX.tar.gz`.
2. Calcular SHA-256 de cada uno.
3. Guardar los SHA-256 en el `build.lock` (ver sección 6).
4. Colocar estos APKINDEX en `{chroot}/var/cache/apk/` antes de ejecutar `apk add`. Así Alpine usa exactamente ese snapshot para resolver paquetes.

Este mecanismo garantiza que un build en modo `--locked`:
1. Lee el SHA-256 del APKINDEX guardado.
2. Descarga APKINDEX y verifica que el SHA-256 coincide. Si Alpine ya publicó un APKINDEX más nuevo (que tiene otro SHA-256), el build falla con mensaje claro — debe usarse exactamente el snapshot pinned.
3. Si Alpine aún sirve el APKINDEX histórico (no garantizado, pueden rotarlo), el build procede con las versiones exactas.

### Tratamiento de la limitación de retención

Alpine no garantiza servir APKINDEX históricos de edge indefinidamente. Eventualmente un `--locked` con edge viejo puede fallar porque el APKINDEX exacto ya no está disponible en el CDN.

Estrategias:
1. **Para el maintainer:** si querés garantizar reproducibilidad a largo plazo, autohospedar un espejo del APKINDEX junto a las imágenes publicadas.
2. **Para builds que necesitan reproducibilidad fuerte:** usar versión estable (`alpine_version = "3.21"`) en lugar de edge.
3. **Por default (edge):** el builder asume que la reproducibilidad tiene una ventana de tiempo limitada (días/semanas). Documentar esto claramente.

### Mensajes de error y warnings

- En Phase 1: si `alpine_version = "edge"`, emitir warning informativo: "Using Alpine edge. Builds may have limited long-term reproducibility."
- Al instalar paquetes con `--locked` y edge: verificar APKINDEX SHA-256. Si no coincide, error claro explicando que Alpine puede haber actualizado el snapshot y sugerir regenerar el lock.

### Modificaciones en otras secciones

**build.lock (sección 6):** ya actualizado arriba para incluir `apkindex_main_sha256`, `apkindex_community_sha256`, `apkindex_retrieved_at`.

**CVE tracking (sección 21):** el feed de secdb usa `https://secdb.alpinelinux.org/edge/main.json` para edge, `https://secdb.alpinelinux.org/v{version}/main.json` para estables.

**Validation (sección 7):** validar que `alpine_version` es `"edge"` o matchea regex `^\d+\.\d+$` (sin soportar `v` prefix para evitar ambigüedad).

**Documentación generada (sección 12):** el `.md` registra `Alpine edge (snapshot 2025-04-17)` en lugar de solo `Alpine 3.21`.

---

## 25. Actualización de CLAUDE.md y README.md

### CLAUDE.md

Después de implementar todas las mejoras, actualizar `CLAUDE.md` con:

1. **Arquitectura actualizada:**
   - Estructura de módulos final (`src/` completo).
   - Diagrama de flujo de las 7 fases con las decisiones de dry-run/resume/locked.
   - Sistema de guards RAII.
   - Sistema de `Action` + `Phase` trait.
   - Sistema de secretos (`Secret<T>`, `CommandArg`).
   - Sistema de variantes de boards (sección 22).
   - Sistema de kernel-info.json (sección 23).

2. **Decisiones técnicas importantes con su rationale:**
   - Por qué bwrap + qemu-user-static en vez de cross-toolchain puro.
   - Por qué mke2fs -d en vez de loop mounts.
   - Por qué minisign en vez de GPG.
   - Por qué OpenRC (viene con Alpine).
   - Por qué cgroups v2 obligatorio.
   - Por qué no cache compartida entre boards.
   - Por qué Alpine edge como default y su impacto en reproducibilidad.
   - Por qué usamos armbian/build parseado vs GitHub API para kernel-info.
   - Por qué pineamos APKINDEX para reproducibilidad con edge.

3. **Convenciones de código:**
   - `Result<T>` + `anyhow::Context`.
   - Nunca `unwrap()` en código productivo (excepto tests).
   - Todos los recursos adquiridos deben tener guard RAII.
   - Errores acumulados (`Vec<ValidationError>`) antes de retornar, no abortar al primero.
   - Logging a archivo + terminal via `SecureLogger`.
   - Secretos nunca como argumentos de comandos, siempre via stdin.
   - Las fases consumen `EffectiveBoardConfig` (post-merge), no `board.toml` + `variant.toml` directamente.

4. **Estado del proyecto:**
   - Qué boards están soportados (con variantes).
   - Qué features están implementadas vs planeadas.
   - `kernel-info.json`: última fecha de actualización y cómo regenerarlo.

5. **Testing:**
   - Cómo correr tests unit/integration/smoke.
   - Qué cubre cada nivel.
   - Tests específicos para variant merging.
   - Tests para el parser de archivos de Armbian.

6. **Debugging comunes:**
   - Kernel build cuelga → check watchdog.
   - Build no reproduce bit-a-bit → timestamps en mke2fs.
   - Imagen no bootea → sección de troubleshooting con herramientas diagnósticas.
   - APKINDEX mismatch con `--locked` → Alpine rotó el snapshot, regenerar lock.
   - `retrieve-kernel-information` falla → ver mensajes específicos (tarball download, git ls-remote, raw.githubusercontent.com).

7. **Flujo de maintainer:**
   - Cuándo y cómo actualizar `kernel-info.json`.
   - Cómo agregar un board nuevo (con o sin variants).
   - Cómo agregar un variant a un board existente.
   - Políticas de deprecación.

### README.md

Reescribir desde cero con la estructura final. Secciones:

**1. Introduction:**
- Qué es el proyecto y qué problema resuelve.
- Características principales (bullet list).
- Boards soportados actualmente (tabla con status y variantes).

**2. Quick start:**
- Install host dependencies (comando exacto para Ubuntu/Debian/Arch).
- Clone repo.
- Edit `config.toml` (ejemplo mínimo usando family y variant).
- Run `alpine-sbc-builder build`.
- Flash con `alpine-sbc-builder flash`.

**3. Installation:**
- Host dependencies completas con sus paquetes en diferentes distros.
- Setup de binfmt_misc para aarch64.
- Install del builder (cargo install o download binary).

**4. Configuration:**
- Documentación completa del `config.toml` con todos los campos.
- Ejemplos para diferentes casos de uso (servidor minimal, servidor con containers, build para CI).
- Herencia de configs.
- Selección de Alpine (edge vs stable).
- Selección de kernel (family vs explícito).

**5. Boards y variantes:**
- Cómo agregar un board nuevo (link a `docs/adding-a-board.md`).
- Cómo agregar un variant a un board existente.
- Lista de boards soportados con su status, variantes disponibles, y mantenedor.
- Qué hardware está verificado en cada variant.

**6. Kernel management:**
- Explicación del sistema `kernel-info.json`.
- Cómo elegir una family.
- Cuándo usar especificación explícita vs family.
- Cómo actualizar `kernel-info.json` (solo maintainers).
- Compatibilidad SoC ↔ family.

**7. Advanced usage:**
- Hooks (con ejemplos de cada tipo).
- Firma y verificación con minisign.
- Reproducibilidad con `build.lock` (incluyendo limitaciones con edge).
- `--resume`, `--dry-run`, `--locked`.
- CVE tracking.
- Comandos: `retrieve-kernel-information`, `show-effective-config`, `index`, `verify`, `flash`, `check-cves`.

**8. Security:**
- Modelo de amenazas.
- Cómo verificar una imagen descargada (incluyendo la public key).
- SSH hardening defaults.
- Sysctl hardening defaults.
- Advertencia sobre hooks (código arbitrario).
- Consideraciones sobre Alpine edge y reproducibilidad.

**9. Contributing:**
- Guidelines para PRs.
- Cómo agregar un board nuevo (con o sin variantes).
- Cómo correr tests.
- Cómo mantener `kernel-info.json` actualizado.

**10. Troubleshooting:**
- Kernel build falla.
- Imagen no bootea (serial console debugging).
- Podman rootless no funciona.
- Red no funciona después del boot.
- `--locked` falla por APKINDEX mismatch.
- Family no encontrada en `kernel-info.json`.

**11. License y agradecimientos.**

---

## Consideraciones finales para el agente

1. **Orden sugerido de implementación:**
   - Primero: secciones 1, 2, 5 (estado, cleanup, secretos) — infraestructura crítica.
   - Segundo: sección 22 (variantes de boards) — afecta el schema de todas las demás.
   - Tercero: sección 24 (Alpine edge) — afecta descarga de minirootfs y lockfile.
   - Cuarto: sección 23 (kernel-info.json) — simplifica la especificación de kernel.
   - Quinto: sección 7 (validación de board.toml) — previene muchos errores.
   - Sexto: secciones 3, 6, 8 (verificación, lockfile, retry de red) — robustez.
   - Séptimo: secciones 4, 10 (dry-run, observabilidad) — UX.
   - Octavo: secciones 11, 12 (testing, docs) — mantenibilidad.
   - Noveno: secciones 13-21 (features adicionales).
   - Último: sección 25 (actualizar CLAUDE.md y README.md).

2. **Commits incrementales:** cada sección debe implementarse en uno o pocos commits atómicos, no todo en un gran commit.

3. **Tests antes de merge:** cada sección que agrega funcionalidad debe agregar tests correspondientes.

4. **Compatibilidad hacia atrás:**
   - El config.toml que funcionaba antes (con `[user]` singular) debe seguir funcionando. Deprecaciones con warnings, no errores.
   - Los `board.toml` sin variantes siguen funcionando sin cambios.
   - Un config sin `family` del kernel-info sigue funcionando si usa especificación explícita.

5. **Migración de la Orange Pi 5 Plus:** el board existente como `orangepi5plus` debe migrarse a `orangepi5` con `variant = "plus"` en este mismo cambio. Actualizar todos los ejemplos, tests y fixtures existentes para reflejar la nueva estructura.

6. **No sobre-ingenierar:** mantenerse dentro del scope definido. No agregar features no pedidas.

7. **Documentar decisiones en commits:** si una implementación requiere una decisión entre varias opciones razonables, mencionar el rationale en el commit message.

8. **Preguntar ante ambigüedad:** si algo en la spec es ambiguo, preguntar antes de implementar. No asumir.

9. **kernel-info.json inicial:** como parte de la implementación de la sección 23, generar un `kernel-info.json` inicial committeado al repo que incluya al menos las families compatibles con el Orange Pi 5 (rockchip64-current, rockchip64-edge, rockchip64-legacy). Esto da a los usuarios algo funcional desde el día 1.
