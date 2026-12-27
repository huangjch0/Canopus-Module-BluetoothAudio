# BandMusic 传歌协议（原生桥模块通道）

手机直连 SPP + authkey，经 MiWear L2 `0x43` 的 CanopusConnect
（CPC2 opcode 19/20/21，`NO_REPLY`）与模块 `bluetooth_audio` 互发
binary 消息。仅固件 `3.101.043` 注册监听。证据：
`native/Canopus/docs/canopus-services-specification.md` §2.11、
`sdk/rust/canopus-runtime/src/connect.rs`、
`manager/service/canopus_supervisor_connect.c`。

## 传输约束（决定协议形状）

| 方向 | 上限 | 说明 |
|---|---|---|
| 手机 → 模块 binary data | ≤ 2031 B | L2 payload 2048 − connect 头 2 − 模块 id `bluetooth_audio` 15。大帧环 16 槽；小环回退时 payload 512，data ≤ 495 |
| 模块 → 手机 | ≤ 480 B | `CANOPUS_CONNECT_DATA_MAX`，一消息一帧；发出事件环 4 槽（回退 2 槽），满时 `send` 返回 busy |
| 可靠性 | 无 | 环满静默丢帧、无逐帧回复（NO_REPLY）。靠 ACK 水位 + 手机超时重传恢复 |

手机必须先对模块 id `bluetooth_audio` 注册 listen（opcode 19），
否则模块的 ACK/DONE/STATE 无处投递（`remote_listening` 为假时
Supervisor 直接不排队）。

## 帧格式

一消息一帧，首字节为类型。

### 手机 → 模块

| 类型 | 名称 | 载荷 |
|---|---|---|
| 1 | BEGIN | JSON：`{"id","ext","size","crc32","title","artist","album","durationMs","chunkSize"}` |
| 2 | DATA | `[seq u32LE][offset u32LE][payload]`，`offset == seq*chunkSize`，payload 长 = `min(chunkSize, size-offset)` |
| 3 | END | JSON：`{"id"}`（id 可省略） |
| 4 | ABORT | JSON：`{"id"}`（id 可省略） |
| 5 | QUERY | JSON：`{"id"}`（可为空对象） |

BEGIN 字段约束（模块白名单校验，不合格回 DONE `ok:false`）：

- `id`：`[A-Za-z0-9_-]{1,48}`（即落盘文件名 `<id>.<ext>`）。
- `ext`：小写后须在 `mp3 m4a aac flac opus wav ogg` 内。
- `size`：1 … 128 MiB。
- `crc32`：整文件 CRC-32/IEEE，无符号十进制整数。
- `chunkSize`：64 … 2022（= 2031 − 9 字节 DATA 头）。小环回退
  （QUERY_DEVICE 报告 max payload 512）时手机应选 ≤ 486。
  推荐大帧 2016。
- `title` ≤ 96 B、`artist`/`album` ≤ 64 B（UTF-8 字节数），
  超限整单拒绝，不截断。`title` 缺省用 `id`。

### 模块 → 手机

均为 `[u8][JSON]`：

| 类型 | 名称 | JSON |
|---|---|---|
| 129 | ACK | `{"id","nextOffset","window"}` |
| 130 | DONE | `{"id","ok","error"}`（`error` 成功时为 `""`） |
| 131 | STATE | `{"receiving","id","received","nextOffset","size","done","dir"}` |

## 流控与重传（手机端必须实现）

- `window = 8 * chunkSize` 字节：手机在途未确认数据不得超过
  `[nextOffset, nextOffset+window)`。窗口外 DATA 被丢弃并回 ACK 纠偏。
- 模块每收到半个窗口（4 片新数据）、或距上次 ACK ≥ 100 ms 且有新
  数据、或收满、或收到重复片时回 ACK。ACK 前先 `fsync` 并落盘
  续传水位，ACK 即代表 `nextOffset` 之前已持久化。
- DATA 按 offset seek 写入，重复/乱序（窗口内）幂等；水位
  `nextOffset` 是从 0 起的连续已收字节数。
- 手机超时（建议 ≥ 500 ms 无 ACK 进展）从最近 ACK 的 `nextOffset`
  重传；丢帧、环满、ACK 丢失都由此恢复。模块发出环满时只保留
  最新一条待发回复，在下一入站帧时重试——手机重发 QUERY 即可
  催出 STATE/最新状态。
- 单会话：新 BEGIN（无论同 id 与否）终止旧会话（保留其 .part
  续传），同 id 即续传重开。

## 落盘与续传

候选音乐目录（按序探测）：

1. `/data/app/com.firefly.bandmusic/files/music`
2. `/data/app/com.firefly.bandmusic/data/music`
3. `/data/quickapp/app/com.firefly.bandmusic/files/music`

先 stat 各候选的 `index.json`，含者优先（快应用实际所在处）；
否则逐个 `mkdir -p` 后试开 `.part`，第一个可写者胜出。选定目录
在 STATE 的 `dir` 字段回报，手机应记录以便排查。

目录内文件：

- `<id>.<ext>.part`：接收中文件，offset seek 写入。
- `<id>.<ext>.part.meta`：续传 sidecar
  `{"id","ext","size","crc32","chunkSize","nextOffset"}`，
  BEGIN 与每次 ACK 时更新。续传水位只信 sidecar（.part 可能因
  乱序写入有空洞，长度不可信），且不超过 .part 实际长度的
  chunk 对齐值；sidecar 与本次 BEGIN 的 size/crc32/chunkSize
  不一致则从 0 重收。BEGIN 的 ACK `nextOffset` 即续传点。
- `<id>.<ext>`：END 校验通过后由 .part rename 而来。
- `bandmusic-import.json`：`[{id,title,artist,album,file,size,
  durationMs,ext}]`，模块幂等合并（同 id 不重复），快应用打开时
  再合并进 `index.json`。现有文件 > 32 KiB 时模块拒绝盲合并，
  DONE 回 `ok:false,error:"import merge failed"`；文件本体已落盘，
  手机重发 BEGIN 会走已完成路径重试合并。

END 语义：未收满回 ACK（手机续传）；收满后流式回读校验
size + CRC32，通过才 rename + 合并 import + DONE `ok:true`。
CRC 不符回 DONE `ok:false,error:"crc32 mismatch"`，保留 .part
但水位清零，下次 BEGIN 全量重收。ABORT 回 DONE
`ok:false,error:"aborted"` 并保留 .part 续传。目标文件已存在且
size+CRC 校验通过时，BEGIN 直接合并 import 并回 DONE `ok:true`
（幂等重发）。

接收期间模块尝试持有 wake lock（`WAKELOCK_SCREEN`，该 target
无纯 CPU 锁）；获取失败不影响传输，END/ABORT 时释放。

## QuickApp JS 桥

`canopus.btaudio.call("transferState","")` 与 `getState` 返回的
快照均内嵌：

```json
"transfer":{"receiving":true,"id":"song-1","received":123456,"size":3456789,"done":false}
```

`received` 为已收唯一字节数（含水位外乱序片），`done` 为最近
一次传输是否成功完成。

## 未验证点（需真机）

- 三个候选目录哪一个是 `internal://files/music` 的真实落点，
  以及 Supervisor FS 对快应用目录的写权限。
- 大帧环在真机是否分配成功（16 槽）还是回退小环；chunkSize
  2016 的实际吞吐与丢帧率。
- 每 ACK 一次 fsync + sidecar 重写的耗时/磨损是否可接受。
- wake lock（屏幕锁）对熄屏接收的实际效果。
- rename 覆盖、read_all/write_all 对 32 KiB import 文件的行为。
