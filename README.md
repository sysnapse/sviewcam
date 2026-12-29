# SViewCam

Rust 桌面客戶端（目標：接 WiFi 相機、看即時串流、截圖、抓「前 X 分鐘」）。
本 repo 現階段只有 **M0 協議驗證 spike**（TICKET-20261115-01）：CLI，無 GUI、無錄影。

## 現況

| 階段 | 內容 | 狀態 |
|---|---|---|
| M0 | `rtsp-core` ＋ `tools/probe` ＋ `tools/replay` ＋ 合成 fixture | in-dev（fixture 標準 1–2 已可驗；真機標準 3–5 待相機測試窗） |
| M1 | `camcore` 磁碟環形緩衝 ＋ SQLite 索引 ＋ 啟動復原 | in-dev（AC1–AC4 已綠；AC5 為 `#[ignore]` 手動跑） |
| M2 | `camcore::export`／`snapshot` ＋ `tools/camctl`（無損 MP4、跨 gap 分檔、回溯截圖） | in-dev（管線證據；真機證據待 k10） |
| M3–M5 | camd 常駐、egui GUI、杰理骨架 | ticket draft |

## 目標架構（v3 規劃）

- **adapter trait**（協議層）：只含開流／取 SDP／設參數等相機協議操作，實作有 `sview`（主力）與 `jl`（杰理原型，預設停用）。
- **core**：拉流、磁碟分段環形緩衝、截圖、匯出。環形緩衝刻意**不放** adapter trait——兩台相機都沒有回放能力，緩衝只能客戶端做，放在 core 才不會每換一台機就重寫一次錄影。
- **GUI**：egui。

`rtsp-core` 現時以 `Link` / `LinkFactory` 抽象傳輸層，真機與 fixture 共用同一條重連狀態機；M1 之後把 `sview` 收攏成 adapter trait 的第一個實作即可。

## 快速開始

```sh
cargo test --workspace                 # 全部測試（無相機可跑）
cargo test -p replay --test m1_acceptance            # M1 AC1–AC4
cargo test -p replay --release -- --ignored ac5      # M1 AC5（30 分鐘 @12 Mbps，慢）
cargo run -p replay -- \
  --input fixtures/sview-m0.jsonl \
  --report /tmp/report.json --annexb /tmp/session.h264

# 真機（需要相機熱點 + 權杖）
SVIEW_TOKEN=<32 位數字> cargo run -p probe -- \
  --host 192.168.1.1 --duration 1800 --out /tmp/probe.json
```

`probe` 結束會印 JSON 統計：`rtp_packets`、`rtp_bytes`、`seq_gaps`、`gaps`（重連空窗）、`reconnects`。
沒有 RTP 時 exit code 1；權杖缺失時 exit 2（不會重試）。

`reconnects` 的定義是「斷流後**成功續流**的重連次數」：本會話至少收到一個 RTP 才計入，
與 `gaps` 的收口點（RST→本會話首個 RTP）是同一個事件。（索引的 `gap_ms` 不同：它從前一段
最後一個已寫入 NAL 算起，會比 RST→首個 RTP 多出 RST 偵測延遲，例如 5 秒 recv_timeout；見 M1 章節。）相機 PLAY 200 之後不送流的會話
即使握手全綠也不算續流——它會落入 RST 三類分類（多半是即時拒絕）並計入 `disconnects`，
而不是被誤記成「已重連成功」。

## M1：環形緩衝與段索引

`crates/camcore` 把「拉到的 NAL 流」寫成可回放的 2 秒 MKV 段，並用 SQLite 索引回答「前 X 分鐘在哪些檔案裡」。
時間**一律**取 host 單調時鐘（`Clock::now_ms()`）；相機時鐘停在 1970-01-12，不可用於排序。

| 模組 | 職責 |
|---|---|
| `camcore::ring` | 2 秒一段、GOP 對齊、4 秒強切、滿窗刪最舊、預配置 8 MiB |
| `camcore::mkv` | 自寫 EBML/Matroska：unknown-size Segment、known-size Cluster、SimpleBlock、AVCC CodecPrivate；`scan()` 對截斷檔回報 `truncated` 與「最後一個完整 Cluster 結尾位移」 |
| `camcore::index` | `segments`（`t_start`/`t_end`/`bytes`/`idr_offset`/`gap_ms`/`closed`/`repaired`）＋ `events`（gap、等 IDR、防呆補記、強切、復原動作）。`gap_ms` 可為 NULL：`Some(0)` 是確定連續、`None` 是復原時無從得知，不拿 0 冒充 |
| `camcore::recover` | 啟動掃描雙向收斂：`.mkv.part` 有完整 Cluster 就修復改名、否則丟棄；磁碟有檔但索引沒列 → 收編（`adopted`）或刪檔（`removed_orphan`）；索引有列但檔案不在 → 清列（`pruned`）；索引缺失時按檔名時序重建 |

```sh
cargo run -p replay -- --input fixtures/m1/ac1_six_min.jsonl \
  --record-dir /tmp/rec --retain-minutes 5
cargo run -p replay -- --input fixtures/m1/ac1_six_min.jsonl \
  --record-dir /tmp/rec --recover-only      # 只跑啟動復原掃描
```

- **保留窗**：預設 5 分鐘，上限 15 分鐘（`HARD_MAX_WINDOW_MS`）。要求超過上限時夾住並**輸出一次**警告（`retention.clamped`），不靜默。
- **重連 gap**：空窗收口時 `NalSink::gap()` 通知 ring——關閉當前段、下一段 `gap_ms > 0`，並**等到 IDR 才開段**（重連後先來 P 幀就繼續等，只記一則 `waiting_idr` 事件），gap 前後絕不串成同一段，段首一定可獨立解碼。
  前一段的 `t_end` 停在**最後一個已寫入 NAL 的串流時間**（不是 RST 偵測時刻）；`gap_ms` 是從該段尾到空窗收口（本會話首個 RTP）的長度，**包含 RST 偵測延遲**（例如 RTP 靜默逾時 5 秒）與重連退避。`probe`／`rtsp-core` 報告的 `gaps` 仍是 RST→首個 RTP，與索引 `gap_ms` 只有在 RST 即時判定時才相等。空窗收口的第一個 RTP 若不是 IDR，下一段會再等到後續 IDR 才開段，因此 `next.t_start_ms - prev.t_end_ms` 可能比 `gap_ms` 多出一段等待（最多一個 GOP）。
  因此 `list_segments` 的 `t_start_ms`／`t_end_ms` 與磁碟最後 block、匯出報告一致：snapshot 落在 gap 會 snap 到最近段內（`actual_ms` 誠實回報實際幀），整段請求落在 gap 的 export 會回「範圍內沒有任何段」，不會靜默交出 gap 前的舊畫面。
- **段首 IDR**：`mkv::scan()` 直接讀檔案第一個 SimpleBlock 的 flags 判定 `first_block_keyframe`，驗收測試用它證明段首可獨立解碼，不靠寫入器自己的欄位。
- **防呆補記**：相鄰 NAL 相隔超過 250 ms 卻沒收到 gap 事件時，仍關段並記 `implicit_gap` 事件（有記錄的補記，不是靜默）。
- **合成串流**：fixture 的 `{"type":"synth_stream"}` 在重放時確定性合成 RTP（同一 fixture 每次位元組相同），走既有 `rtp::build` + FU-A 路徑，不需要把 GB 級 base64 塞進 JSONL。

## M2：片段匯出與回溯截圖（camctl）

`camctl` 把 M1 的段檔轉成可播放的 MP4，或從指定時間點截一張 JPEG。匯出**不重編碼**
（`-c copy`），只做無損轉封裝；時間一律是 host 單調時鐘毫秒。

**需求**：`ffmpeg` 與 `ffprobe` 必須在 `PATH`，版本 ≥ 4.4（`camctl` 會先跑 `ffmpeg -version`，
太舊或缺失會明確報錯，不會靜默退回別的二進位）。CI 一律用 ubuntu-latest 的系統 ffmpeg；
arm64／x86_64 devbox 可用 `fixtures/m2/fetch_ffmpeg.sh` 下載釘死版本的靜態檔到 `.tools/ffmpeg/`
（依 `uname -m` 選 arm64 或 amd64，URL 與 sha256 在腳本內，版本 7.0.2；`.tools/` 不進 git）。
Windows 上 `camd`／`camctl`
的 ffmpeg 查找順序見「Windows（x86_64）」節；`ffprobe` 仍以 `PATH` 搜尋。

```sh
# 匯出「最後 3 分鐘到最後 1 分鐘」；相對時間的 anchor 是最後一段的 t_end
cargo run -p camctl -- export --dir /tmp/rec --from -3m --to -1m -o /tmp/clip.mp4 --json

# 截「最後 90 秒」那一點；--at 也是相對 anchor
cargo run -p camctl -- snapshot --dir /tmp/rec --at -90s -o /tmp/snap.jpg --json
```

- **相對時間**：`-3m`、`-90s`、`-1h`、`0`；`0` 代表 anchor 本身。anchor 是索引內**最後一段的
  `t_end`**（不是 wall clock），所以錄影停止後仍可重現。範圍被保留窗 trim 掉時，錯誤訊息會
  帶出目前可用的最早／最晚段，不會默默給出短一半的檔。
- **跨 gap**：相鄰段的 `gap_ms` 大於 0，或兩段邊界不連續且 gap 未知時，輸出會分檔成
  `out.1.mp4`、`out.2.mp4`…，並在 stderr 印出 gap 時點；**不會**把空窗接成連續畫面。
  已知 gap 印 `gap 2000 ms at t=…`；未知 gap 印 `gap 未知（段邊界差 2000 ms）；不靜默拼接`，
  不會把推測值寫成確定值。`--json` 的 `outputs[]` 每檔有 `t_start_ms`／`t_end_ms`，
  `gaps[]` 有 `at_ms`、`gap_ms`（`null`＝未知）。**`--json` 只改 stdout；gap 與警告一律照樣走 stderr。**
- **段落對齊與 4 秒上界**：匯出只選完整段，起點是段首 IDR，所以正常 2 秒段下輸出最多比請求
  早／晚一個段長（<4 秒）。k24 的硬切段最長 16 秒（P-first），這時 4 秒上界**不成立**；程式
  不裁半個 GOP，而是照樣輸出整段，並在 `outputs[]` 給 `padded_before_ms`／`padded_after_ms`
  （實際輸出與請求範圍的差），padding >4000 ms 時 stderr 印警告。
- **P-first 段是終止符，不是成員**：一個輸出只從 `first_block_keyframe=true` 的段開始，往後
  串連續且可獨立解碼的段；碰到 P-first 段就結束這個 run，剩下的範圍另起新 run（必須從下一個
  kf 段開始）。被排除的段會明示：stderr 印
  `注意：N 個段因不可獨立解碼被排除（時間軸不連續）：…`，JSON 的 `excluded_segments[]`
  有 `id` 與 `reason`。不併入不是時間戳問題——P-first 段檔開頭沒有 SPS/PPS，ffmpeg 連讀都
  讀不開，併進來只會得到定格／時戳錯亂但 `-v error` 不一定報錯的檔。
  若請求範圍的起點落在 P-first 段，會跳過它、從範圍內下一個 kf 段開始（列進
  `excluded_segments[]`）；**只要範圍內至少還有一個可獨立解碼的段就輸出、rc=0**，
  只有整個範圍連一個 kf 段都沒有才 rc=2。被排除段造成的時間軸洞只記在
  `excluded_segments[]`，不記進 `gaps[]`（`gaps[]` 只表示索引已知的空窗）。
- **snapshot 的「IDR 對齊」**：解碼起點對齊所屬段的段首 IDR（段檔第一幀），再輸出 `at`
  最近的那個顯示幀；不是把 JPEG 本身壓成 IDR。因此時間誤差是「最近顯示幀」等級（25 fps
  約 40 ms，門檻 500 ms）。`--json` 的 `snapshot` 會帶 `actual_ms`（從 ffmpeg `showinfo`
  的 `pts_time` 解析，不是讀 stdout 的人話）與 `segment_idr_at_ms`（所屬段段首 IDR 時間）。
  `actual_ms` 保證 ≤ `at_ms`（取不晚於要求時間的最近顯示幀）；舊版以 `-ss` seek 可能回
  晚於 `at_ms` 的幀。
- **exit code**：`0` 成功（含跨 gap 分檔；範圍內只要還有一個可獨立解碼的段就成功）、
  `2` 參數／環境／範圍不可得／範圍內完全沒有可獨立解碼的段、`130` 收到 SIGINT
  （會殺掉 ffmpeg child 並清掉 `.k14-*` 暫存，不留半成品）。
- **管線證據免責**：CI 的 AC 是先用 ffmpeg 現生一段合成的 2560×1440 H.264，餵進既有錄影
  路徑得到真段檔，再驗 export／snapshot。這證明的是「管線可處理 1440p」，**不是** SView
  相機真機錄影；真機證據另案（k10）。測試腳本在 `fixtures/m2/gen_1440p.sh`。

## 故障注入 harness（重連鑑別力）

驗收標準 2 要求「故障注入 harness 能檢出錯誤重連實作」，這要靠變異測試證明，
**不是**靠「測試全綠」推論。`scripts/mutant_harness.sh` 把
`crates/rtsp-core/src/session.rs` 的重連決策逐個改成已知錯誤的實作（每次只改一件事、
從暫存副本重建），跑 `cargo test -p rtsp-core --no-fail-fast`，判定規則是：

1. `good`（未變異）必須全綠，否則後續一切檢出無意義；
2. 每個 mutant 必須讓**指定的那一條測試**紅，只紅在別處不算檢出；
3. 注入前會先核對錨點在原始碼裡恰好一個，錨點失效直接 exit 4——否則「注入點消失」會被
   誤報成「測試抓不到」或反過來讓 mutant 靜默退化成 good；
4. 編譯不過**不算檢出**，另報 `COMPILE_ERROR` 並 exit 4，避免把「改壞到編不過」冒充成
   「測試抓到」；
5. 結束以 sha256 核對原始碼已還原（還原失敗 exit 3）。

| mutant | 注入的錯誤 | 必須紅的測試 |
|---|---|---|
| `naive` | 斷流後不重連，把 RST 當正常結束 | `rst_classes::midstream_rst_resets_backoff_after_rtp_success` |
| `mutantA` | 重連但不睡退避（立刻重連） | `rst_classes::midstream_rst_doubles_when_reconnect_gets_no_rtp` |
| `mutantB` | 只要不連號就當缺口（不容忍向後／亂序） | `rst_classes::backward_seq_jump_within_session_is_not_counted_as_loss` |
| `mutantC` | 不分類：定時回收被當中途 RST（白等一次退避） | `rst_classes::timed_recycle_reconnects_immediately_with_zero_backoff` |

四個 mutant 分別對應 protocol 文檔 §11.2（2026-11-15 14:3x 裁定為三類觸發）的
定時回收、即時拒絕、中途 RST，加上序號處理。

### 兩條由 harness 逼出來的修正（不是先想好的）

1. **mutantB 原本逃逸**。原因是舊測試只覆蓋「重連後序號重置」（那發生在會話邊界，
   `last_seq` 本來就該重置）與「向前缺口」，**沒有任何一條測試碰到「同一會話內序號向後跳」**。
   RTP 走 UDP，亂序屬預期行為，而 §12 未證清單並沒有排除它。補了
   `backward_seq_jump_within_session_is_not_counted_as_loss` 與
   `forward_gap_within_session_is_counted_once` 兩條後才發現：原本的實作把 `last_seq`
   無條件更新成最新收到的序號，於是向後那包會把 high-water mark 拉回去，
   令下一個正常包被**重複**計成缺口。現行實作（`session.rs` 序號段）只認「向前」：
   重複包與向後包計入 `out_of_order`，不動 mark。
2. **環形距離的符號陷阱**。`p.seq.wrapping_sub(prev) as i32` 對 u16 來說永遠非負，
   所以「`ahead < 0` 視為向後」那種分支是死碼，寫的時候看著合理、跑起來永遠不成立。
   現行以 u16 距離 `d` 判斷：`d == 1` 連號、`1 < d < 0x4000` 向前缺口、
   `d == 0 || d >= 0xC000` 亂序／重複、`0x4000 <= d < 0xC000` 屬「無法區分丟了大半圈與
   來源重置序號」的 §12 未證情況，選擇推進 mark 但不計丟包（留在舊 mark 會令之後每包
   都判成異常，卡死檢測是更壞的失敗模式）。

### 跑法

```sh
sh scripts/mutant_harness.sh              # good + 4 個 mutant，全部檢出才 exit 0
sh scripts/mutant_harness.sh mutantB      # 只跑一個
sh scripts/verify_all.sh                  # workspace 測試 → replay → harness → git 狀態
```

只用 POSIX sh ＋ busybox 工具（cargo、awk、sed、grep、sha256sum）。**刻意不用 python3**：
devbox 的 rust 模板是 alpine，容器內以 uid 1000 執行、`apk add` 會被拒，因此 python 版
harness 在驗收環境跑不起來；`fixtures/gen_sview_m0.py`（重生 fixture）仍需要 python3，
要在有 python3 的機器上跑，commit 的是生成的 `.jsonl`。


## 重連策略：按 RST 類別分別退避（protocol 文檔 §11.2）

單一退避不夠：相機有兩類已知 RST，加上時序尚未解釋的觸發。`session.rs` 在每次斷流時先分類，
再按類別決定退避（`RstClass`、`ReconnectPolicy`）：

| 類別 | 判別 | 動作 |
|---|---|---|
| `TimedRecycle` 定時回收 | 距上次 PLAY 成功 ≥ 45 s | 立即重連、退避歸零（設計內行為，不是故障） |
| `ImmediateReject` 即時拒絕 | 距 PLAY < 10 s 且本會話從未收到 RTP | 0.5→1→2→4 s（夾在 `max` 10 s 之下）；連續 5 次即停並報錯 |
| `MidStream` 中途 RST | 其他，**含未解釋的觸發**（例如觀測到的 ~31 s 短拉） | 1 s 起、每次加倍、成功收流後重置 |

另外有重連風暴上限：10 分鐘內超過 40 次重連即停止並上報，不讓它 quietly 燒 CPU。
「成功」的定義是**收到本會話第一個 RTP**，不是 PLAY 成功——即時拒絕的會話同樣會 PLAY 成功
然後 <10 s 被 RST，用 PLAY 當成功會令 5 次上限永遠不觸發。

報告多了四個欄位：`rst_timed_recycle`、`rst_immediate_reject`、`rst_midstream`、`backoff_ms`。

**門檻是設定值，不是寫死的常數。** `ReconnectPolicy` 的 `timed_recycle_after`（預設 45 s）、
`immediate_reject_before`（預設 10 s）、`immediate_ladder`、`immediate_limit`（5）、
`midstream_initial`（1 s）、`storm_window`／`storm_max_reconnects`（10 分鐘／40 次）全部由呼叫方提供，
`session.rs` 內沒有任何 `60` 秒硬編碼。實測 Δ 分桶與三類的對應：

| 實測 Δ | 落到哪一類 | 備註 |
|---|---|---|
| <10 s 且從未收 RTP | `ImmediateReject` | 即時拒絕，走階梯退避 |
| 約 31 s（Mine 觀測 5 次，exit 0，成因未定案） | `MidStream` | 未解釋的觸發不另設假設；要分開處理就把 `immediate_reject_before` 調成 32 s 之類，屬設定變更 |
| 約 60 s（59–64 s 定時回收） | `TimedRecycle` | 由 `timed_recycle_after` 判定，不看「60」這個數字 |
| 其他（有收流後被斷） | `MidStream` | 1 s 起、加倍、成功後重置 |

**不要寫死 60 秒**：60–64 s 只是「≥45 s」這個門檻下的一個觀測值；若日後實測發現回收週期改變，
改設定即可，不用改狀態機。

## camd 常駐錄影與 camctl（M3 切片 1）

`camd` 是常駐程序：拉流 → 寫段 → 更新索引，控制面只有一個本機端點（Unix 為 Unix domain
socket，Windows 為 named pipe）。`camctl status`
與 `camctl list-segments` 透過它查狀態，不用碰索引檔。

**socket 路徑解析順序**（第一個存在者為準，`--socket` 最優先）：

1. `--socket <path>`
2. `$SVCAM_SOCKET`
3. `$XDG_RUNTIME_DIR/sviewcam/camd.sock`
4. `$HOME/.local/state/sviewcam/camd.sock`

**Windows（named pipe）**：端點不是檔案路徑，解析順序是 `--socket` > `$SVCAM_SOCKET` >
預設 `\\.\pipe\sviewcam-camd-<USERNAME>`。`USERNAME` 只保留 ASCII 英數字與 `._-`，其餘字元換成 `_`；空值時用
`sviewcam-camd-default`。`--socket`／`$SVCAM_SOCKET` 可寫完整 `\\.\pipe\<name>`（也接受 `\\?\pipe\<name>`）
或裸 pipe 名（自動補 `\\.\pipe\`）；裸名不可含 `\` 或 `/`，空名是參數錯誤。`camd`／`camctl`／`camui` 共用同一解析。

**協議**：每行一個 JSON。請求 `{"id":1,"proto_version":1,"method":"status","params":{}}`，
回應 `{"id":1,"result":{…}}` 或 `{"id":1,"error":{"code":"…","message":"…"}}`。
`proto_version` 必須是 `1`；版本檢查在 method dispatch **之前**（`ping` 也不例外），
不符回 `PROTO_VERSION` 且 camd 不退出、連線可以繼續送正確版本。

方法只有三個：

| method | params | 說明 |
|---|---|---|
| `status` | — | `camd{version,pid,uptime_ms,socket,data_dir}`、`camera{state,last_frame_uptime_ms,reconnects,next_retry_ms,last_error}`、`recording{current_segment,segments,total_bytes,latest_end_ms,last_error,last_error_seq}`、`fps` |
| `list_segments` | `from`／`to`（可選，串流毫秒）、`limit`（1–1000，預設 100） | 最近 `limit` 筆，回 `segment_id/name/t_start_ms/t_end_ms/bytes/first_block_keyframe/gap_ms`（`segment_id` 不含副檔名，`name` 是磁碟檔名） |
| `ping` | — | `{pong,uptime_ms,proto_version}` |

**時間基準只有一個**：索引的 `t_start`／`t_end`（串流毫秒）。`uptime_ms` 是 host 時間，
兩者不互換；`camctl list-segments --from -3m` 的錨點是 `status.recording.latest_end_ms`
（不是 `now`），`--json` 會印換算後的 `from_ms`／`to_ms`。

**`fps` 目前固定是 `null`**：`FpsEstimator` 需要 RTP 90 kHz timestamp，切片 1 的
`NalSink::nal_at` 只有串流毫秒；把 RTP timestamp 帶進 sink 是切片 2 的事，這裡不硬湊。

**`status.camera.next_retry_ms`**：下一次重試前剩餘的 host 單調毫秒（`null`＝目前沒有排定的
重試，例如已連上或剛開始連線）。它是用 `rtsp-core` 實際 sleep 的值倒數出來的——`ConnectFailed`
與 `Rst` 事件都帶同一個 `retry_in_ms`（`next_backoff` 算出的退避），camd 只把它換成截止時間，
不另寫一份常數；RST 退避（中途斷流 1 s 起、定時回收 0 ms、即時拒絕走階梯）也一樣準。

**`status.recording.last_error`／`last_error_seq`**：`last_error` 是最近一次寫入失敗的字串
（磁碟滿、目錄消失等），**非破壞性讀取**（`peek_error`）：任何數量的輪詢者看到的是同一筆，
不會有人把錯誤「取走」讓別人看不到。`last_error_seq` 是累計失敗次數（單調遞增、成功不歸零、
`take_error` 只清 error 不清 seq）；要判斷是否又發生新的失敗，看 seq 有沒有增加。寫入失敗後
writer 會繼續嘗試，磁碟恢復後自動續寫，camd 不因此退出。

**錯誤碼**：`BAD_REQUEST`（JSON 壞或欄位缺）、`UNKNOWN_METHOD`、`BAD_PARAMS`（
`from > to`、`limit` 超界）、`PROTO_VERSION`（帶 `data{expected,got}`）、
`LINE_TOO_LONG`（單行 >64 KiB，只關該連線、camd 不退出、其他連線照服務）、`INTERNAL`。

**camd 行為**：

- 啟動順序是「先 `recover` 再 bind socket」：復原掃描跑完才對外服務，`status` 看到的
  索引不是半復原狀態。
- 單實例：Unix 的 `camd.lock` 與 socket 同目錄，Windows 則放在資料目錄（`--dir`），內容都是 pid。第二個 camd 非零 exit，訊息
  `camd 已在執行（pid N，socket …，鎖 …）`；stale lock（pid 不存在）會接手。
- 無相機時不退出：退避 1 s → 2 s → 4 s …（上限 30 s），`status.camera.state` 會是
  `Disconnected` 或 `WaitingForNic`（DNS／網路不可達）。
- 跨行程時間軸：`camd.timeline` 記住上次寫到的串流時間，重啟後從那裡接續，空窗
  **等到第一個 IDR 才開段**並如實記進 `gap_ms`；不會出現「時間倒退造成的重疊段」。
  `gap_ms` 從前一段最後一個已寫入 NAL 算到空窗收口（包含 RST 偵測延遲，如 5 秒 recv_timeout）。
- 開段前的連續多次 gap（例如還沒等到 IDR 又斷一次）**累加**進下一段的 `gap_ms`，原因以
  「；」串接，不會讓後一次空窗覆蓋前一次。
- 收工（SIGTERM／SIGINT）：先 `finish()` 關閉當前段並記 `finished`，之後拉流執行緒再送來的
  NAL／gap 一律忽略，不再開新段、不留 `.part`；索引列與磁碟 `.mkv` 一致。
- socket 目錄權限（Unix）：只有 **camd 這次自己新建** 的目錄會設成 `0700`；父目錄若本來就存在
  （例如 `--socket /tmp/camd.sock` 的 `/tmp`），camd 一個位元都不改。socket 本身一律 `0600`。
  Windows named pipe 不建立檔案，沒有這道權限步驟，也不會殘留 socket 檔。

**`camctl status`／`list-segments` 退出碼**：`0` 成功；`2` socket 不存在／連不上／
協議錯誤（`PROTO_VERSION`、`BAD_PARAMS` 等，錯誤訊息會印解析出的 socket 路徑）。
`--json` 把協議 JSON 原樣寫 stdout，人看的摘要一律走 stderr。

**`camd-replay` 只給測試用**：CI 沒有相機，`camd-replay` 開一個假 RTSP 端點（
`--h264 <file>` 可餵真 Annex B 視訊，否則送確定性合成 bitstream）。正式 `camd`
沒有 `--input` 這類旗標，正常 RTSP 路徑完全不知道它的存在。

## camd IPC 匯出／截圖與取消（M3 切片 2）

除了狀態查詢，`camd` 也把既有的 `camcore::export`／`camcore::snapshot` 暴露成 IPC
方法，`camctl` 兩條通道都保留：

- `camctl export --dir <資料目錄> …`：CLI 直連磁碟（切片 1 既有行為）。
- `camctl export --ipc --socket <socket> …`：把要求送給正在錄影的 camd 執行。

兩條通道對同一組輸入的輸出 **位元組等價**（`ffmpeg -c copy` 的結果相同，測試以
`sha256sum` 三組素材、每組三輪比對）。

### 新增方法

| 方法 | params | result |
| --- | --- | --- |
| `export` | `output`（絕對路徑）、`from_ms`、`to_ms`、`force?`、`progress?` | 與 `camctl export --json` 同一物件 |
| `snapshot` | `output`（絕對路徑）、`at_ms`、`force?`、`progress?` | 與 `camctl snapshot --json` 同一物件（`{"snapshot":{…}}`） |
| `subscribe` | `task_id?`（省略＝目前任務） | 先串流既有事件，之後即時轉發；結束後回 `{"task_id","subscribed":true}` |
| `cancel` | `task_id?`（省略＝目前任務） | `{"cancelled":bool,"task_id":N}` |

`progress: true` 才在**發起請求的那條連線**上串流事件；預設不串流，讓一般的一次性
`call` 不會先讀到 `event` 行。事件形狀：

```json
{"id":7,"event":"progress","task_id":7,"phase":"remux","segments_done":12,"segments_total":151,"outputs_done":0,"outputs_total":1,"out_ms":3421}
{"id":7,"event":"state","task_id":7,"state":"done","out_ms":19021}
```

`phase` 是 `remux`（把每個段無損轉成 0 基準暫存）或 `output`（concat＋轉封裝）。
`out_ms` 是 **任務開始以來的 host 單調毫秒**，不是串流時間；串流時間一律看
`from_ms`／`to_ms` 與報告裡的 `t_start_ms`／`t_end_ms`。

### 取消與 BUSY

- `cancel` 或**發起請求的連線斷開**都會取消任務：camd 設取消旗標、25 ms 內 kill
  ffmpeg 子程序並 `wait` 回收，`TempFiles` 清掉 concat list、zero-based remux 暫存與
  `.part`；之後 2 秒內 `status` 可回應、下一個匯出可以照常執行。
- 同時只允許一個長任務。忙碌時第二個 `export`／`snapshot` 立即回 `BUSY`（帶
  `data.task_id`），不排隊；`status`／`list_segments`／`ping` 不受影響。
- 暫存檔沿用 `.k14-<pid>-*` 前綴（`camcore` 既有命名），匯出結束或取消後目錄不留任何
  `.k14-*`／`.concat`／`.part`。

### 新錯誤碼

`BUSY`、`CANCELLED`、`TASK_NOT_FOUND`；範圍錯誤仍是 `BAD_PARAMS`，並帶
`data.available_from_ms`／`data.available_to_ms`。錯誤 JSON 與 `camctl --json` 的
`{"error":{code,message,data?}}` 同一個形狀。

### 版本互打

- 新 `camctl` 打舊 `camd`：新方法回 `UNKNOWN_METHOD`，`camctl` 以 rc=2 印出原因；
  舊方法（`status`／`list_segments`／`ping`）照常。
- 舊 `camctl` 打新 `camd`：新舊方法都可用（協議只做加法，`PROTO_VERSION` 不變）。

### `camctl --ipc` 退出碼

`0` 成功；`2` 連不上／協議錯誤／camd 回 `BAD_PARAMS`／`BUSY`／`CANCELLED`；
`130` 使用者在匯出中按 Ctrl-C（camctl 送 `cancel`、印「已取消（SIGINT）」）。
`--json` 成功時把協議 result 原樣寫 stdout，人看的進度與警告一律走 stderr。

## 權杖檔與開機自啟（M3 切片 3）

### 權杖來源與 `camctl token set`

`camd`／`probe` 的權杖可來自環境變數或 0600 檔案（不做 keyring／憑證儲存，不新增外部 crate）：

- 環境變數：`camd --token-env <VAR>`（預設 `SVIEW_TOKEN`）、`probe --token-env`（預設 `SVIEW_TOKEN`）。
- 檔案：`camd --token-file <PATH>`。`--token-file` 與 `--token-env` 若**同時顯式指定** → rc=2，
  錯誤訊息不含權杖內容。檔案不存在、不是一般檔、Unix 上 owner 不是當前 uid，或 group／other
  有任一權限 bit（必須恰好 `0600`）→ rc=2。
- 預設路徑（`camctl token set` 沒給 `--token-file` 時；`camd` 一定要顯式給旗標）：
  Unix `$XDG_CONFIG_HOME/sviewcam/token`，否則 `~/.config/sviewcam/token`；
  Windows `%APPDATA%\sviewcam\token`。
  路徑解析只用 `std::env`；缺 `HOME`（或 `XDG_CONFIG_HOME` 與 `HOME` 都沒有）、
  `APPDATA`／`LOCALAPPDATA` → rc=2 並說明缺哪個變數。
- `camctl token set [--token-file <PATH>]`：**只從 stdin 讀**一行權杖（去掉結尾換行），
  拒絕空內容、多行、>4096 bytes（rc=2，不寫檔）。寫入時新建目錄 `0700`、檔案 `0600`，
  以同目錄 tmp 檔＋rename 原子替換；成功只印路徑與權限，**不印權杖**。
- 權杖不出現在 argv、log、`status` JSON、報告或 repo；`fixtures/` 只用合成樣本。
- Windows 上 ACL 不強制（只靠使用者目錄預設權限）；**此存法不防同機其他使用者**讀取。

### `camctl autostart`（三平台使用者層自啟）

`camctl autostart [--platform linux|macos|windows] [--install] [--camd <PATH>]
[--data-dir <DIR>] [--uri <RTSP_URI>] [--token-file <PATH>] [--socket <PATH>]`

- 不帶 `--install` 是 **dry-run**：印出平台、會寫入的路徑、會建立的目錄、會執行的命令與
  範本全文；**不建立任何目錄或檔案**（測試比對執行前後整棵目錄樹）。
- `--install` 寫入目前平台的使用者層設定檔並執行對應命令；非目前平台 → rc=2 且不寫檔。
- 範本放 `packaging/{linux,macos,windows}/`（編譯時 `include_str!` 進 `camctl`）：

| 平台 | 寫入 | 安裝命令 |
| --- | --- | --- |
| Linux | `$XDG_CONFIG_HOME/systemd/user/sviewcam-camd.service`（否則 `~/.config/...`） | `systemctl --user daemon-reload`、`systemctl --user enable --now sviewcam-camd.service` |
| macOS | `~/Library/LaunchAgents/com.sviewcam.camd.plist` | `launchctl bootstrap gui/<uid> <plist>`；log 在 `~/Library/Logs/sviewcam/camd.log` |
| Windows | `%APPDATA%\sviewcam\camd-task.xml` | `schtasks /Create /TN SViewCamCamd /XML <xml> /F`、`schtasks /Run /TN SViewCamCamd` |

- 預設資料目錄（沒給 `--data-dir`）：Unix `$XDG_DATA_HOME/sviewcam`，否則
  `~/.local/share/sviewcam`；Windows `%LOCALAPPDATA%\sviewcam`。`--camd` 省略時先找
  `camctl` 同目錄的 `camd`，再找 `PATH`（一律轉絕對路徑寫進設定）。
- 退出碼：`0` 成功；`2` 參數／環境／平台不符（不寫檔）；`1` 寫檔或安裝命令失敗
  （**保留已寫入的檔案**，印出失敗的命令與 stderr 摘要）。

### 無桌面／無相機退避

`camd` 在沒有 `DISPLAY`／`WAYLAND_DISPLAY`／`DBUS_SESSION_BUS_ADDRESS`、相機或網路不可達時
不退出，`status.camera.state` 顯示 `Disconnected` 或 `WaitingForNic`，並在 stderr 印：

```
camd: 相機連線失敗 #1：io: Connection refused (os error 111)；退避 1000 ms 後重試
```

退避值 `D` 就是 session 實際 sleep 的那個值（`rtsp-core` 的 `Event::ConnectFailed.retry_in_ms`，
由 `next_backoff` 計算，camd 不另寫常數）；`camd` 的 policy 是 `initial=1s, factor=2, max=30s`，
序列 `1000, 2000, 4000, 8000, 16000, 30000, 30000…` ms，整合測試同時驗 log 五行與實際重試
間隔（±30%），單元測試釘住上限 30000 ms。

### 未驗項（刻意留在後續切片）

- **AC① Linux `systemctl --user` 實際 active 狀態未驗**：devbox／CI 沒有 systemd user session，
  本切片只交付「檔案內容、路徑、命令正確」與 dry-run／假命令 `--install` 測試。
- **AC③ 重開機後 60 秒內開始錄影**（真正重開機驗證）已移到 k33，本切片不驗。
- Windows／macOS 的 `--install` 命令在 Linux 上只驗「非目前平台 rc=2、不寫檔」，
  實機 `schtasks`／`launchctl` 未在此環境執行。
- **單實例鎖的判活**：Linux 讀 `/proc/<pid>/stat`（殭屍 `Z`／已死 `X` → stale）與
  `/proc/<pid>/comm`（必須是 `camd`，pid 被其他程式重用 → stale）已在 CI 驗證；Windows 改以
  `OpenProcess` + `WaitForSingleObject` 判活（k41），但 stale 鎖接手未在 Windows 實機另行驗證；
  macOS 沒有 `/proc`，仍保守地把「有 pid 就算活著」，也未在實機驗證。
- `CAMD_ACC_FFPROBE` 優先序只是測試端環境變數解析（`ffprobe_bin_with` 單元測試釘住），
  不改產品程式；`CAMD_ACC_FFMPEG` 指向靜態套件時仍取同目錄 `ffprobe` 作為 fallback。

## camui 桌面前端（M4 切片 1＋切片 2 即時預覽＋切片 3 設定頁）

`camui` 是 egui 桌面視窗：連到 `camd`（走 `camipc` 的本機行協議：Unix socket；Windows named pipe），
顯示狀態與 `list_segments` 時間軸、拖曳選點後用 `snapshot` 取 JPEG 並顯示、按鈕截圖／
從選點範圍（預設 ±5 秒）匯出（吃 `export` 的進度事件、可取消），以及切片 2 的**即時預覽**
（按鈕開關，背景序列輪詢 `live_frame`，一次只有一個請求在途，約 250 ms 一幀），與切片 3 的
**設定頁**（顯示目前保留窗，切換 5／15 分鐘後按「套用」由背景執行緒送 `set_config`，不阻塞 UI）。
狀態列與時間軸每秒自動重新輪詢 `status`／`list_segments`（不重設目前選點；段被保留窗移除、
選點超出新範圍時才夾回可回看區間）。
沒有相機時只要 camd 有已落盤段仍可回看。

```
camui [--socket <PATH>] [--output-dir <DIR>]
camui --headless [--socket <PATH>] [--output-dir <DIR>]
      [--at-ms <MS>] [--export [--from-ms <MS> --to-ms <MS>] [--output <PATH>] [--force]]
      [--live-ms <MS>] [--set-retain <MIN>]
```

- `--socket` 省略時與 `camctl` 同一解析順序（`$SVCAM_SOCKET` → `$XDG_RUNTIME_DIR/sviewcam/camd.sock`
  → `$HOME/.local/state/sviewcam/camd.sock`）。
- `--output-dir` 預設 `camui-out`（相對目前工作目錄）；預設輸出檔名
  `snapshot-<at_ms>.jpg`、`export-<from>-<to>.mp4`，都在此目錄下。
- **相對路徑規則**：文字欄／`--output-dir`／`--output` 的相對路徑一律以 camui 的目前工作目錄
  轉成絕對路徑後才送 camd（camd 要求絕對路徑）；文字欄／路徑參數指向目錄時拒絕（結構化錯誤，
  不 panic）。GUI 截圖／匯出路徑欄清空時退回該操作的預設路徑；命令列 `--output-dir ""`／
  `--output ""` 由 clap 直接拒絕（rc=2，stdout 無 JSON，不進 headless 固定 JSON 輸出）。
  不存在的中間目錄會建立。
- 時間軸滑桿拖曳：背景送 snapshot（舊 generation 的回應直接丟棄，慢回應不會覆蓋新選點）；
  取消按鈕送 `cancel`（空 params＝當前任務），或直接關閉視窗／SIGTERM 使 export 連線關閉，
  由 camd 的「連線 EOF 即取消」語義停止長任務。關窗後行程退出、camd 繼續錄影。
- 匯出結果面板顯示 `outputs`／`gaps`／`excluded_segments`／`warnings`；錯誤一律顯示結構化
  `{code, message, data}`（不 panic）。
- **即時預覽**：按「即時預覽」開始、按「停止即時預覽」或關窗即停；關閉／關窗時若
  `live_frame` 正在解碼，camui 行程結束使連線關閉，camd 依 `on_disconnect` 取消並回收
  ffmpeg 子程序。UI 顯示規則：`NO_FRAME`（開頭尚無可解 IDR）顯示「等待畫面」，不是錯誤卡片；
  `LIVE_STALE` 顯示「畫面停滯（age > 2000 ms）」；`BUSY`（其他長任務佔用中）靜默重試；
  其他錯誤顯示結構化 `{code, message, data}` 並停止輪詢，不影響 camd 錄影。
  若 camd 版本不支援即時預覽而回 `UNKNOWN_METHOD`，camui 以結構化錯誤顯示並停止即時預覽
  （其他既有功能照常；headless 遇 `UNKNOWN_METHOD` 為 `ok:false`、rc=2）。
- **設定頁**：顯示目前保留窗（`retain_minutes`、`source`、`persisted`）；5／15 單選＋「套用」
  按鈕。套用在背景執行緒執行（`WorkerMsg::ConfigApplied`，舊 generation 回應丟棄），UI 不阻塞、
  套用中按鈕停用並顯示 spinner；成功後目前值更新，結果字串顯示「已套用」。錯誤以結構化訊息顯示：
  `BUSY`／`BAD_PARAMS`／`INTERNAL` 顯示 `camd 錯誤 <code>：<message>（<data>）`；若 camd 版本
  不支援設定而回 `UNKNOWN_METHOD`，顯示「camd 版本不支援設定（UNKNOWN_METHOD）」。
  錯誤不 panic、不改既有錄影。設定頁只接受 5 或 15，非法值在 camui 端即為 `Usage` 錯誤，不送 IPC。

### `camui --headless`（CI／退出測試入口，與 GUI 共用同一個 `CamuiController`）

headless 只跑一次 controller 路徑，stdout 固定輸出以下 JSON（單一物件，不隨版本增刪鍵）：

| 欄位 | 內容 |
| --- | --- |
| `ok` | `true` 成功、`false` 失敗（失敗時 rc=2） |
| `socket` | 解析後實際連線的 socket 路徑 |
| `status` | `status` 結果（物件；失敗前未取得則 `null`） |
| `timeline` | `{first_ms, last_ms, segments}`（失敗前未取得則 `null`） |
| `snapshot` | `{at_ms, actual_ms, width, height, path, segment, segment_idr_at_ms, elapsed_ms}` 或 `null` |
| `export` | `export` 的 `ExportReport` 物件，或 `null` |
| `export_progress` | 收到的 progress 事件陣列（可能為空） |
| `live` | 未給 `--live-ms` 時為 `null`；否則 `{duration_ms, count, median_interval_ms, max_age_ms, frames, error}`（見下） |
| `config` | 未給 `--set-retain` 時為 `null`；否則成功時為 camd 的 `config` 物件（`retain_minutes`／`retain_window_ms`／`source`／`cli_override`／`config_file`／`persisted`），失敗時為 `null`（錯誤在 `error`） |
| `error` | `{code, message, data?}` 或 `null`（`code` 沿用 camipc 錯誤碼，如 `BAD_PARAMS`／`CANCELLED`／`BUSY`／`NO_FRAME`／`LIVE_STALE`） |

`timeline.last_ms` 是最後一段的 `t_end_ms`，也是 **exclusive 右端**（camd snapshot 要求
`at_ms < available_to`，即 `at_ms < last_ms`）；可回看的最大整數時間點是 `last_ms - 1`。
`--at-ms` 省略時取 `last_ms - 1`；`--at-ms` 等於或大於 `last_ms` 時夾到 `last_ms - 1`；
不在可用段內（例如落在段間 gap）會 snap 到最近的可回看點，且不會吸附到任何段的 exclusive
`t_end`。`--export` 預設範圍是選點 ±5 秒（夾在可用範圍），`--from-ms`／`--to-ms` 可覆蓋。
`--headless` 的 `snapshot` 結果欄位與 GUI 一樣來自同一個 controller（含 IPC、ffmpeg、讀檔與
JPEG 解碼）。

`--live-ms <MS>`：以 headless 序列輪詢 `live_frame` 持續 `MS` 毫秒（與 GUI 同一個 controller、
同一個 250 ms 間隔，一次只送一個請求）。`live.frames` 每筆欄位固定為：
`{seq, wall_ms, frame_ms, stream_now_ms, age_ms, width, height, path, bytes, decode_ms,
elapsed_ms, sha256}`，其中 `wall_ms` 是相對開始輪詢的 host 單調毫秒、`elapsed_ms` 是該幀
controller 往返＋JPEG 解碼耗時、`sha256` 是解碼後 RGBA 的雜湊。`live.median_interval_ms`
是相鄰 `wall_ms` 差的中位數（下中位整數）。瞬時錯誤（`LIVE_STALE`、`NO_FRAME` 且 `reason=no_idr_yet`）會重試到
`--live-ms` deadline，有畫面時不算失敗（error 維持 `null`）；非瞬時錯誤（`BAD_PARAMS`、
`BUSY` 等）立即停止並回 `ok:false`、rc=2；一幀都沒有時 deadline 回最後的瞬時錯誤、
rc=2。`live.error` 與頂層 `error` 都是結構化錯誤；`live.count` 只算成功幀。

`--set-retain <MIN>`：不要求 timeline 非空（沒有 segment 也可設定），只接受 5 或 15。成功回
`ok:true`、頂層 `config` 填 camd 回傳的 `config` 物件、`status.config` 同步為新值；非法值（例如 7）
或 camd 回錯誤時 `ok:false`、rc=2、`config:null`，錯誤在 `error`（camui 端非法值不送 IPC）；
舊 camd 回 `UNKNOWN_METHOD` 亦同。成功時 camd 依下方 `set_config` 契約寫入設定檔。
`--set-retain` 與 `--live-ms` 同時給時，**`--set-retain` 優先**：只跑設定流程，`live` 不執行、
固定維持 `null`。`--set-retain` 流程第一步 `status` 就失敗時，`config` 為 `null`、錯誤在 `error`。

### 執行期保留窗 IPC：`set_config` 與持久化（切片 3，加法兼容；`proto_version` 仍為 1）

- 請求：`{"method":"set_config","params":{"retain_minutes":5|15}}`。**params 只接受這唯一一個鍵**：
  必須是物件且只含 `retain_minutes`；任何其他鍵（例如 `x`、`other`、空字串鍵）一律回
  `BAD_PARAMS`，形狀檢查在任何狀態／檔案變更之前完成。值只接受整數 5 或 15；缺欄位、字串、
  其他數字（例如 4／6／7／14／16）一律回 `BAD_PARAMS`，且**不改值、不寫檔**。
- 成功回應：`{"config":{...}}`，物件欄位與 `status.config` 相同。`PROTO_VERSION` 維持 1；
  舊 camd 對未知方法回 `UNKNOWN_METHOD`，camui 顯示「camd 版本不支援設定」。
- 錯誤：`BAD_PARAMS`（參數非法）；`BUSY`（`export`／`snapshot` 長任務正在進行，先不搶 trim／
  不刪段）；`INTERNAL`（設定檔寫入失敗，或寫檔成功但 ring 更新／trim 失敗）。`set_config` 是短同步
  請求、不佔 `tasks` 長任務鎖，可與 `live_frame` 並行（live 只讀記憶體 GOP cache）；不使用
  `CANCELLED`。
- `status.config`（新增頂層鍵；既有欄位不變）：`{retain_minutes, retain_window_ms, source,
  cli_override, config_file, persisted}`。
  - `source`：`default`（預設 5）／`persisted`（讀自設定檔）／`cli`（本次啟動有顯式
    `--retain-minutes`）／`runtime`（本次執行期由 `set_config` 設定）。
  - `cli_override`：本次啟動是否有顯式 `--retain-minutes`。
  - `config_file`：實際使用的設定檔路徑；無法解析（無 `HOME`／`XDG_CONFIG_HOME` 等）時 `null`。
  - `persisted`：**設定檔路徑可解析即為 `true`**（即使檔案尚未建立或內容無效，之後仍可由
    `set_config` 寫入）；無法解析時 `false`，此時 `set_config` 仍可在執行期生效但不寫檔。無
    `HOME`／`XDG_CONFIG_HOME` 只印警告、不擋啟動。
- 保留窗行為（沿用「只多留不早刪」）：`RingWriter` 只新增 `set_retention_window_ms`，不改
  `handle_nal`／切段條件／`close_segment`／`trim` 判斷式。15→5 在 `set_config` 內立即 trim 到
  5 分鐘窗（`latest_end - oldest_start > window + segment_ms` 才刪，索引列與磁碟檔一起移除）；
  5→15 只更新視窗、不刪段，之後新進段保留到 15 分鐘。**提高保留窗不會恢復已刪段**。
  trim 途中若某段刪除失敗（例如檔案被權限阻擋或替換成目錄），`set_retention_window_ms` 還原
  window 並回 `INTERNAL`；但**失敗前已刪掉的段不會回滾**（索引列與磁碟檔維持已刪狀態），屬
  部分完成，不假裝原子。
- 持久化（預設開啟）：Unix `<config>/sviewcam/config.json`（`XDG_CONFIG_HOME` 或
  `HOME/.config`）；Windows `%APPDATA%\sviewcam\config.json`；可用 `camd --config-file <PATH>`
  覆寫。內容 `{"version":1,"retain_minutes":5|15}`。啟動優先序：**CLI `--retain-minutes` 顯式
  > 合法持久化值 > 預設 5**；CLI 顯式不改寫設定檔；執行期 `set_config` 照樣寫檔（即使
  `cli_override=true`），下次不帶 CLI 時沿用，若下次仍帶 CLI 則 CLI 仍優先。
- 寫入順序與原子性：先建父目錄、寫同目錄 tmp（`.{filename}.{pid}.{seq}.tmp`）、`sync_all`、
  `rename` 覆蓋目標（Unix 再盡力 fsync 父目錄）；成功後才更新記憶體與 ring。寫檔失敗回
  `INTERNAL`，訊息「寫入設定檔失敗，保留窗未變更：…」，記憶體值與既有段都不變、tmp 清除；
  寫檔成功但 ring setter／trim 失敗回 `INTERNAL`，訊息「更新保留窗失敗：…（設定檔已更新、
  本次執行期值未生效）」，不偷偷回成功。
- 壞檔回退：缺檔＝無持久化值；壞 JSON／非物件／`version` 缺或不是 1／`retain_minutes` 缺或不是
  5 或 15 → stderr 一則 `警告：設定檔 <path> 無效（…）；忽略並回退，不刪除檔案`，照優先序回退
  （預設 5），不 crash、不刪檔；未知欄位忽略。`--config-file` 指向無法建立的路徑時啟動仍成功，
  `persisted` 依「路徑可解析」判定。
- 實作位置：`bins/camd/src/config.rs`、`bins/camd/src/lib.rs`、`crates/camipc/src/{proto,paths,lib}.rs`、
  `crates/camcore/src/ring.rs`、`bins/camui/src/{backend,controller,main,ui}.rs`。

### `camd` 即時預覽 IPC：`live_frame`（切片 2，加法兼容；`proto_version` 仍為 1）

- 請求：`{"method":"live_frame","params":{"output":"<絕對路徑 jpg>"}}`。`output` 必須是絕對路徑、
  父目錄存在、不是目錄；同名輸出會覆蓋；暫存檔（`.k36-<pid>-live-<n>.{h264,jpg}.tmp`）放在
  `output` 同目錄，成功後 rename 到 `output`，失敗或取消一律清除。
- 成功回應：`{"live":{"output":"<路徑>","frame_ms":<串流毫秒>,"stream_now_ms":<串流毫秒>,
  "age_ms":<毫秒>,"max_age_ms":2000,"width":<px>,"height":<px>,"bytes":<jpg 位元組>,
  "decode_ms":<ffmpeg 解碼毫秒>}}`。
  - `frame_ms`：最後一個 VCL NAL（IDR/P slice）抵達時對應的串流時間（camd 單調時鐘）。
  - `age_ms`：camd 單調時鐘量到「解碼開始前距最後一個 VCL NAL 抵達多久」。
  - `stream_now_ms`：衍生的串流時間，定義為 `frame_ms + age_ms`，**不是 host 時間**。
  - `decode_ms`：本次 ffmpeg 解碼耗時。
- 畫面來源：camd 在記憶體保存「最近一個 IDR 起的最新 GOP」＋目前 SPS/PPS（**只支援 H.264**，
  ffmpeg 以 `-f h264` 解 Annex-B），上限 **8 MiB**（超過就丟棄該 GOP 等下一個 IDR，不影響錄影）。
  cache 於 `stream` 連線重啟、`gap`／`implicit_gap`、`Rst`／`ConnectFailed`／`Finished` 事件時清空；
  清空後要等下一個 IDR。`live_frame` 不佔 `tasks` 長任務鎖，也不改既有
  `status`／`list_segments`／`snapshot`／`export` 語義。
- 錯誤碼（`{code, message, data?}`）：
  - `NO_FRAME`：尚無可解畫面。`data.reason` 為 `no_idr_yet`（尚未收到 IDR）或 `cache_overflow`
    （GOP 超過 8 MiB 被丟棄，等下一個 IDR）。
  - `LIVE_STALE`：`age_ms > 2000`（`LIVE_MAX_AGE_MS=2000`），避免拿停滯舊畫面當即時。
    `data` 為 `{frame_ms, stream_now_ms, age_ms, max_age_ms}`。
  - `BUSY`：已有另一條連線的 `live_frame` 正在解碼（單一 live slot；不與 `export`／`snapshot`
    的 `tasks` 鎖互斥）。
  - `BAD_PARAMS`：`output` 非絕對路徑／缺欄位／父目錄不存在／指向目錄。
  - `INTERNAL`：ffmpeg 啟動或解碼失敗等。
  - `CANCELLED`：解碼途中呼叫端斷線（`on_disconnect`）或 camd 關機（SIGTERM/SIGINT 最多等
    1 秒收尾）而取消。
- 實作位置：`bins/camd/src/live.rs`；camipc 方法／錯誤碼在 `crates/camipc/src/proto.rs`；
  camui 端在 `bins/camui/src/{controller,main,ui}.rs`。

### 未驗邊界

- 本切片沒有檔案選擇對話框（未引入 dialog crate）：路徑是文字欄＋預設命名。
- ≤2 秒量測的是 controller 路徑（送出 snapshot → 收到 JPEG → 解碼成 RGBA，headless 可量）；
  egui texture 上傳與實際螢幕繪製未在此環境量測（devbox／CI 無桌面）。
- Windows 的 `camui --headless` 已在 Windows CI 走 named pipe 端到端驗證；Windows GUI 實窗渲染與
  macOS 視窗／路徑行為未驗。
- 即時預覽的 GUI 實窗（按鈕、texture 上傳、螢幕繪製、實際拖曳與即時畫面手感）在
  devbox／CI 無顯示器環境**未驗**：AC①／②／③ 量的是 controller／headless 路徑與真 camd 的
  `live_frame`；GUI 與 headless 共用同一個 `CamuiController` 的 `live_frame_to`。
- 設定頁 GUI 實窗（5／15 單選、套用按鈕、背景 worker 回應的視覺呈現與點擊）在無顯示器環境
  **未驗**；已驗的是 controller 假 backend 單元測試（非法 7 不送 IPC、成功回 config、`BUSY`／
  `BAD_PARAMS`／`INTERNAL`／`UNKNOWN_METHOD` 錯誤文字）與 headless `--set-retain` 對真 camd。
- Windows 的設定頁 GUI 未驗；設定檔路徑（`%APPDATA%\sviewcam\config.json`）與 `MoveFileExW`
  原子替換已實作，但 Windows 上沒有自動化測試（`retain_config` 為 Unix-only）；macOS 未驗。
- Windows 的 `live_frame`／即時預覽與 macOS 的即時預覽未納入自動化；`live_frame` cache 只支援
  H.264 路徑（`-f h264`），其他 codec 不在本切片。
- 截圖／匯出檔案選擇與進度細節以現有 IPC 參數為限；切片 2 新增 `live_frame`，切片 3 新增
  `set_config` 與 `status.config`（皆為加法兼容，既有方法語義不變）。

## M5 相機協議 adapter（sview／jl 骨架）

- trait `Adapter` 在 `crates/rtsp-core/src/adapter/mod.rs`：`name()`、`set_params(StreamParams)`、
  `open(&Endpoint)` 回 `StreamPlan { config: SessionConfig, factory: Box<dyn LinkFactory> }`，
  `parse_sdp(&str)` 回 `SdpInfo`。adapter 只管協議入口；拉流、重連、緩衝與匯出留在 core。
- `SviewAdapter`（sview，主力）：重用既有 `TcpLinkFactory`、`SessionConfig` 與 `sdp::parse`；
  `Endpoint { host, rtsp_port, token }`，預設串流路徑 `/test.264`，可用
  `StreamParams { stream_path: Some("/...") }` 覆寫（不接受空白或空字串）。不改既有 session／camd
  路徑與斷言。
- `JlAdapter`（杰理）：**未經真機驗證**。目前只有 trait 骨架：`open` 與 `parse_sdp` 回
  `Error::Unsupported`，不建立連線、不做功能。feature `jl` **預設關閉**；關閉時 `jl` 模組不編入，
  主線 `cargo test --locked --workspace` 不受影響。開啟後才編譯 jl 骨架與其 fixture 測試。
- feature 用法：`cargo test -p rtsp-core --features jl`；不引入新外部 crate。
- fixture：`adapter_sview_fixture` 用既有 `fixtures/sview-m0.jsonl` 與 `ReplayFactory` 走完整
  session 狀態機，並用 `SviewAdapter::parse_sdp` 解析 fixture 內的 SDP；`fixtures/jl-skeleton.jsonl`
  只是未經真機驗證的骨架占位（非真機錄製，0 步驟、0 連線），不放在 `fixtures/m1/`。

## Windows（x86_64）

k41 新增 Windows x86_64 建置與執行支援；Unix（Linux／macOS）既有行為不變。協議、方法、錯誤碼與
`proto_version` 1 都和 Unix 相同，以下只列平台差異。

### 端點、資料目錄與行程

- **資料目錄**：`camd --dir` 仍為必填（與 Unix 相同）；`camctl autostart` 的 Windows 建議／預設值是
  `%LOCALAPPDATA%\sviewcam`。單實例鎖在 Windows 放在 `--dir` 下的 `camd.lock`（Unix 仍與 socket 同目錄）。
- **named pipe 端點**：預設 `\\.\pipe\sviewcam-camd-<USERNAME>`；`USERNAME` 只保留 ASCII 英數字與
  `._-`，其餘字元換成 `_`，空值時用 `sviewcam-camd-default`。`--socket`／`$SVCAM_SOCKET` 的寫法與解析
  順序見「camd 常駐錄影與 camctl」節。
- pipe 不建立檔案，因此沒有 Unix socket 的 `0700`／`0600` 權限步驟，也不會殘留 socket 檔。
- PowerShell 範例：

```powershell
$pipe = "\\.\pipe\sviewcam-camd-$env:USERNAME"
camd.exe --dir "$env:LOCALAPPDATA\sviewcam" --socket $pipe --uri rtsp://192.168.1.1:554/test.264
camctl.exe status --socket $pipe --json
```

- **關機**：Windows 以 `SetConsoleCtrlHandler` 設定與 Unix SIGTERM／SIGINT 相同的 shutdown flag；
  Unix 訊號行為不變。
- **同步 pipe 為何用 `PeekNamedPipe` 輪詢**：Windows 同步 named pipe 的 file object 會序列化 I/O；
  同一 pipe 上阻塞中的 `ReadFile` 會擋住另一 handle 的 `WriteFile`，同步請求／回應會互等死鎖。
  Windows 伺服端因此每 2 ms `PeekNamedPipe`，確認有資料才做一次 `ReadFile`，再交給既有 worker
  寫回應；Unix 仍用 `BufReader` 行讀取。單行 64 KiB 上限、`LINE_TOO_LONG`、EOF 取消與其他錯誤碼不變。
- **設定與權杖檔**：設定檔 `%APPDATA%\sviewcam\config.json`，以
  `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)` 原子替換；權杖檔 `%APPDATA%\sviewcam\token`，
  Windows 上**不強制 ACL**（只靠使用者目錄預設權限，見「權杖紀律」）。`camctl autostart` 的 Windows
  任務路徑與既有 `packaging/windows/camd-task.xml` 不變。

### ffmpeg.exe 的位置

- Windows 的 `camd`／`camctl` 不必把 `ffmpeg` 放進 `PATH`，`--ffmpeg` 可省略，解析順序為：
  `--ffmpeg <PATH>` > 環境變數 `CAMD_ACC_FFMPEG` > 與執行檔同目錄的 `ffmpeg.exe` > `PATH` 的 `ffmpeg.exe`。
- Unix 行為不變：`--ffmpeg` 省略時用 `ffmpeg`（找 `PATH`），`CAMD_ACC_FFMPEG` 仍只是測試端環境變數。
- 因此 Windows 可把 `ffmpeg.exe` 放在 `camd.exe`／`camctl.exe` 旁，或安裝到 `PATH`。Windows CI 使用釘死
  版本的 BtbN/FFmpeg-Builds `autobuild-2026-12-16-13-58` win64 GPL 靜態包
  （`ffmpeg-n8.1.4-41-gffe6cbcbb3-win64-gpl-8.1.zip`，sha256
  `2ccea6f639a37ca7fa8961513bec0ac23ec1e15e2aa95c16b8404fe0640802ce`）。`camui` 的截圖／匯出／
  即時預覽都由 `camd` 呼叫 ffmpeg。

### 測試與未驗邊界

- Windows CI（`.github/workflows/windows.yml`）在 `windows-latest` 上跑
  `cargo build -j 2 --locked --workspace --bins`、`camipc` 的 `windows_pipe`、`camui` 的 `windows_e2e`，
  以及完整 `cargo test -j 2 --locked --workspace --no-fail-fast`。
- 依賴 Unix 語意（訊號、Unix domain socket 檔、`/proc`、0700／0600 權限、unlink 開啟中檔案）的測試檔
  以 `#![cfg(unix)]` 在 Windows 編成空測試；完整 target 清單與每個 target 的理由見本票 PR 說明。
  Windows 端另以 `windows_pipe`（named pipe 協議、超長行、EOF）與 `windows_e2e`（camd-replay → camd →
  camctl status/list-segments → camui --headless 截圖 → camctl export --ipc → ffprobe）覆蓋。
- **未驗邊界**：
  - `camui` GUI 實窗渲染、texture 上傳與按鈕互動在 Windows 沒有顯示器環境，未驗；Windows CI 只跑
    `camui --headless`。
  - Windows 權杖檔的 ACL 未強制、未驗（只靠使用者目錄預設權限）。
  - `SetConsoleCtrlHandler` 關機路徑（Ctrl-C／Ctrl-Break／關閉 console）沒有自動化測試；Windows 上
    關機時最後一段收尾的實機行為未驗。
  - macOS 不在本票範圍：本次沒有在 macOS 上建置或執行測試，既有 macOS 行為未驗。
  - Windows 上的設定頁 GUI、設定持久化與 `live_frame`／即時預覽未納入自動化測試。

## 權杖紀律

SViewWifi 權杖由使用者從自己的配對資料／抓包取得：

- 只從環境變數（`probe --token-env`、`camd --token-env`，預設 `SVIEW_TOKEN`）或 `camd --token-file` 讀；
- 不寫入 repo、不寫入報告、不寫入日誌、不進 `--json`；
- `fixtures/` 只用合成樣本，真機錄製含權杖者不得 commit。

## 協議要點（來自技術文檔）

1. RTSP over TCP 554，路徑 `/test.264`；**DESCRIBE 必須帶 `SViewWifi` 頭**，所以 ffplay/ffmpeg 帶不了，須自寫客戶端。
2. SETUP 回應的 `destination` / `source` / `server_port=0-0` 全部不可信；RTP 實際打去我方申請的 `client_port`。
3. PLAY 的 URL 要帶結尾斜線，並帶 `Range: npt=0-`。
4. `sprop-parameter-sets` 的 base64 本身已含 `00 00 00 01`，寫 Annex-B 前必須先剝。
5. 相機開流後約 60–70 秒主動 RST；重連是核心功能，不是異常處理。
6. 上行 UDP 13000 有 16-byte 心跳（約 2 秒），模板 `28…79 00 00 00`。

## 文件

- 技術文檔：《自用 Wi-Fi 相機串流協議還原（SViewWifi）》2026-11-11
- 規劃：SViewCam Rust 架構規劃 v3
- Ticket：`sviewcam-tickets-2026-11-15.md`（Product + Develop 流程）
