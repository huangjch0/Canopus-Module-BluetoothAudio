# BandMusic 文件服务协议（原生桥模块通道）

与传歌共用 CanopusConnect 通道（模块 `bluetooth_audio`，仅固件
`3.101.043` 注册监听）、connect 回调与锁，帧类型与传歌（1–5 /
129–131）不重叠。传输约束同 `docs/transfer-protocol.md`：手机→模块
binary data ≤ 2031 B，模块→手机单消息 ≤ 480 B，无逐帧回复、环满
静默丢帧，靠 `req` 对应、超时重发与 offset 续传恢复。手机必须先
对模块 id `bluetooth_audio` 注册 listen，否则回复无处投递。

实现分层：core 纯协议层 `crates/bluetooth-audio-core/src/filesvc.rs`
（通用 `Service<Fs>`，host 测试接临时目录后端），device 层
`crates/bluetooth-audio-device/src/target/file_service.rs` 把 `Fs`
接到 Supervisor FS ABI（opendir/readdir/stat/mkdir/remove/rmdir/
rename/open/read/write/seek/sync）。readdir 只给名称（上限 64 B）
与是否目录，大小/mtime 由模块逐项 stat 补齐；非 UTF-8 文件名跳过
（无法在 JSON 中表示、也无法被后续请求寻址）。

## 帧格式

一消息一帧，首字节为类型。`req` 为手机自选 u32 请求号，回复原样
带回（DATA_DOWN 除外，它靠 offset 对应）。

### 手机 → 模块

| 类型 | 名称 | 载荷 |
|---|---|---|
| 10 | LIST | JSON：`{"req","path","offset"}`（offset 为条目序号，缺省 0） |
| 11 | STAT | JSON：`{"req","path"}` |
| 12 | DELETE | JSON：`{"req","path","recursive"}`（recursive 缺省 false） |
| 13 | DOWNLOAD | JSON：`{"req","path","offset"}`（offset 为字节偏移，缺省 0） |
| 14 | UPLOAD_BEGIN | JSON：`{"req","path","size","crc32","chunkSize"}` |
| 15 | UPLOAD_DATA | `[seq u32LE][offset u32LE][payload]`，`offset == seq*chunkSize` |
| 16 | UPLOAD_END | JSON：`{"req"}`（须与 UPLOAD_BEGIN 的 req 一致） |
| 17 | DF | JSON：`{"req"}` |
| 18 | RENAME | JSON：`{"req","from","to"}` |
| 19 | MKDIR | JSON：`{"req","path"}` |

### 模块 → 手机（单消息 ≤ 480 B）

| 类型 | 名称 | 载荷 |
|---|---|---|
| 140 | LIST_RESP | JSON：`{"req","path","total","offset","entries":[{"n","s","d","t"}],"more"}` |
| 141 | STAT_RESP | JSON：`{"req","path","exists","size","dir","mtime"}` |
| 142 | RESULT | JSON：`{"req","op","ok","error"}`（`error` 成功时为 `""`） |
| 143 | DATA_DOWN | `[seq u32LE][offset u32LE][payload ≤ 440]`，`seq == offset/440` |
| 144 | DF_RESP | JSON：`{"req","total","free"}` |
| 145 | ACK_UP | JSON：`{"req","nextOffset","window"}` |

`op` 取值：`list`、`stat`、`delete`、`download`、`upload`、`rename`、
`mkdir`。`error` 为短字符串：`bad path`、`protected`、`not found`、
`not dir`、`is dir`、`exists`、`not empty`、`bad offset`、`bad size`、
`bad chunkSize`、`bad upload json`、`bad frame`、`no upload session`、
`req mismatch`、`crc32 mismatch`、`rename failed`、`write failed`、
`too deep`、`too many entries`、`rmdir unsupported`、`io error`。

## 路径规则与保护

- 路径必须为 `/`（仅 LIST/STAT，列/查顶层）、`/data` 本身或
  `/data/...`；总长 ≤ 160 B。禁止 `..`/`.` 段、空段（`//`）、尾随
  `/`、反斜杠与控制字符，违者回 RESULT `bad path`。
- 删除保护：`/`、`/data`、`/data/app`、`/data/quickapp`、`/data/RAM`、
  `/data/nobusiness` 及 `/data/canopus` 整棵子树（Supervisor 与模块
  注册表所在）不可删除，回 RESULT `protected`。同一保护名单也禁止
  RENAME 的源与目标、UPLOAD 覆盖、MKDIR 落点；但在 `/data/app`、
  `/data/quickapp` 内部写文件/建目录不受限。LIST/STAT/DOWNLOAD
  只读操作不受保护名单限制。
- RENAME 目标已存在回 `exists`（不覆盖）；MKDIR 已存在回 `exists`，
  且只建一级（父目录须存在）；DELETE 不存在回 `not found`；
  非递归删非空目录回 `not empty`。递归删除深度上限 16、节点上限
  8192，超限回 `too deep`/`too many entries`（可能已部分删除）。
  `rmdir` 需 Supervisor FS 服务 v2，不支持时回 `rmdir unsupported`。
- STAT 不存在不报错：STAT_RESP `exists:false,size:0,dir:false,mtime:0`。

## LIST 分页

模块一遍 readdir 数出 `total` 并收集 `offset` 之后的候选条目，
逐项 stat 后按 480 B 预算装页：`entries` 中 `n`=名称、`s`=大小、
`d`=是否目录、`t`=mtime（秒）。`more:true` 表示还有下一页，手机
以 `offset + entries.length` 续发 LIST。条目顺序为 readdir 原始
顺序，分页期间目录变化可能导致重复/遗漏，手机应容忍。LIST 目标
不存在回 RESULT `not found`，非目录回 `not dir`。

## DF

Supervisor FS ABI 无 statvfs，DF_RESP 恒回 `total:0,free:0` 表示
**未知**，手机不得据此判断空间不足。

## DOWNLOAD（模块 → 手机流式）

- 先 STAT 拿 `size`。DOWNLOAD 从 `offset` 起逐片发 DATA_DOWN
  （payload 440 B，末片可短）；文件大小恰为 440 整数倍或
  `offset == size` 时补发一片空 payload 作为结束标记。流正常结束
  后模块再发 RESULT `{"op":"download","ok":true}`。
- 发出环满（busy）或单次请求已发 64 片时模块停发且不报错；手机在
  流停滞/超时后以自己下一个期望 offset 重发 DOWNLOAD 续传。片按
  offset 幂等，重复片直接丢弃。环满时被挡下的那片会作为待发回复
  在下一入站帧时先行补发，可能与续传首片重复，同样按 offset 去重。
- 目标为目录回 `is dir`，不存在回 `not found`，`offset > size`
  回 `bad offset`。

## UPLOAD（手机 → 模块，复用传歌机制）

- UPLOAD_BEGIN 校验：`size` 0 … 512 MiB，`crc32` 为整文件
  CRC-32/IEEE，`chunkSize` 64 … 2022（小环回退时手机应选 ≤ 486，
  同传歌）。数据写入 `<path>.part`，续传水位存 `<path>.part.meta`
  sidecar（格式同传歌），校验通过后 rename 覆盖目标；父目录须
  已存在。目标已是相同 size+CRC 时 ACK_UP 直接回
  `nextOffset=size`，UPLOAD_END 回 ok（幂等重传）。
- ACK_UP 的 `nextOffset` 为续传水位（BEGIN 回复即续传点），
  `window = 8 * chunkSize`：在途未确认数据不得超过
  `[nextOffset, nextOffset+window)`，窗口外片丢弃并回 ACK_UP 纠偏。
  ACK 策略同传歌：半个窗口、距上次 ACK ≥ 100 ms 且有新数据、收满、
  或收到重复片时回 ACK；ACK 前先 sync 并落盘 sidecar，ACK 即代表
  `nextOffset` 之前已持久化。DATA 按 offset seek 写入，重复/乱序
  （窗口内）幂等。手机超时从最近 ACK 的 `nextOffset` 重传。
- UPLOAD_END：未收满回 ACK_UP（手机续传）；收满后流式回读校验
  size + CRC32，通过才 rename + RESULT `ok:true`。CRC 不符回
  RESULT `crc32 mismatch`，保留 `.part` 但水位清零，下次 BEGIN
  全量重收。rename 失败回 `rename failed`，`.part`+sidecar 保留，
  重新 BEGIN+END 可重试 rename。新 UPLOAD_BEGIN 终止旧上传会话
  （保留其 `.part` 续传）；传歌会话与上传会话可并存（共用锁串行
  处理每一帧）。

## 未验证点（需真机）

- opendir/readdir/rmdir 在固件 3.101.043 Supervisor 上的实际行为
  （FS 服务版本、根 `/` 与 `/data` 的可列性、readdir 顺序与名称
  截断、rmdir 错误码）。
- DOWNLOAD 在 4 槽发出环下的实际吞吐与 busy 续传节奏；LIST 对
  大目录（数百条目）逐项 stat 的耗时。
- 递归删除、rename 跨目录在真机 FS 上的语义（覆盖、跨文件系统）。
- 上传大文件时每 ACK 一次 sync + sidecar 重写的耗时/磨损（同传歌）。
