# SViewCam — Windows x86_64 預覽包（v0.1.0-windows.1）

這是 SViewCam 的第一個 Windows x86_64 預覽版（prerelease）。`SViewCam` 是 RTSP 錄影緩衝、
回溯截圖與片段匯出的桌面工具；本包在 Windows 10/11 x64 上以命令列（`camd.exe`／`camctl.exe`）
與桌面介面（`camui.exe`）操作。Unix（Linux／macOS）不在本包範圍。

> 本包**未簽章**：解壓縮後若 Windows Defender 智慧型螢幕（SmartScreen）或防毒軟體提示，
> 請確認下載來源與 `SHA256SUMS.txt` 後再選擇執行；本專案沒有提供程式碼簽章憑證。

## 包內檔案

解壓縮後是一個平面資料夾：

| 檔案 | 用途 |
| --- | --- |
| `camui.exe` | 桌面介面：時間軸、截圖、匯出、即時預覽、保留窗設定 |
| `camd.exe` | 常駐服務：RTSP 拉流、寫 MKV 段、SQLite 索引、控制 named pipe |
| `camctl.exe` | 命令列工具：`status`／`list-segments`／`snapshot`／`export`／`token`／`autostart` |
| `ffmpeg.exe`、`ffprobe.exe` | 第三方 FFmpeg（BtbN/FFmpeg-Builds 靜態建置，見 `THIRD_PARTY_NOTICES.txt`） |
| `README-Windows.md` | 本文件 |
| `THIRD_PARTY_NOTICES.txt` | 第三方元件告知與 GPLv3 對應原始碼附件連結 |
| `FFmpeg-LICENSE.txt` | FFmpeg 建置包附的 GPLv3 全文 |

## 解壓縮與快速開始（cmd）

```bat
mkdir %LOCALAPPDATA%\sviewcam-dist
tar -xf sviewcam-windows-x86_64.zip -C %LOCALAPPDATA%\sviewcam-dist
cd /d %LOCALAPPDATA%\sviewcam-dist
```

也可以用 PowerShell 的 `Expand-Archive -Path .\sviewcam-windows-x86_64.zip -DestinationPath .\sviewcam`。

先驗證下載的 zip（PowerShell）：

```powershell
(Get-FileHash .\sviewcam-windows-x86_64.zip -Algorithm SHA256).Hash.ToLower()
```

輸出應與 `SHA256SUMS.txt` 的第一欄相同（或用 `certutil -hashfile sviewcam-windows-x86_64.zip SHA256`）。

## 啟動 camd 連相機

`camd.exe` 需要 `--dir`（錄影資料目錄，必填）。連到相機的完整命令：

```bat
mkdir %LOCALAPPDATA%\sviewcam
camd.exe --dir "%LOCALAPPDATA%\sviewcam" ^
  --uri "rtsp://192.168.1.1:554/test.264" ^
  --width 2560 --height 1440
```

- `--uri`：相機 RTSP 位址（預設 `rtsp://192.168.1.1:554/test.264`）。
- `--width`／`--height`：寫進 MKV 的視訊寬高（預設 2560／1440）。
- `--dir`：必填。段檔 `seg-*.mkv`、索引 `index.sqlite`、單實例鎖 `camd.lock` 都在這裡。
  建議 `%LOCALAPPDATA%\sviewcam`。
- `--retain-minutes`：保留窗分鐘數（預設 5、上限 15；`0` 視為預設 5，大於 15 夾到 15，其他數值照用）。
  啟動優先序為 CLI `--retain-minutes` > 設定檔 > 預設 5。設定檔 `config.json` 的
  `retain_minutes` 與 `camui` 設定頁／`set_config` 只接受 5 或 15。
- `--config-file`：設定檔路徑，預設 `%APPDATA%\sviewcam\config.json`；內容
  `{"version":1,"retain_minutes":5|15}`。壞檔會印警告並回退，不刪檔。`camui` 設定頁的 5／15
  切換會寫回這個檔案；**提高保留窗不會恢復已刪的舊段**。
- `--socket`：named pipe 端點，省略時見下節。
- `--ffmpeg`：可省略；省略時依序找 `CAMD_ACC_FFMPEG` 環境變數 → 與 `camd.exe` 同目錄的
  `ffmpeg.exe` → `PATH` 的 `ffmpeg.exe`。本包已把 `ffmpeg.exe` 放在同目錄，不用另裝。
- **權杖紀律**：SViewWifi 權杖只從環境變數或權杖檔讀，不從命令列參數讀、不寫日誌。
  可用 `set SVIEW_TOKEN=<token>`（或 `--token-env <NAME>`），或用
  `camctl.exe token set --token-file "%APPDATA%\sviewcam\token"` 寫入權杖檔後以
  `--token-file "%APPDATA%\sviewcam\token"` 啟動。`--token-file` 與 `--token-env` 不可同時指定。

## pipe 名與 `--socket`

- Windows 預設 pipe：`\\.\pipe\sviewcam-camd-<USERNAME>`。`USERNAME` 只保留 ASCII 英數字與
  `._-`，其餘字元換成 `_`；空值時用 `sviewcam-camd-default`。
- 解析順序：`--socket` > 環境變數 `SVCAM_SOCKET` > 預設 pipe。
- `--socket`／`SVCAM_SOCKET` 可寫完整 `\\.\pipe\<name>`（也接受 `\\?\pipe\<name>`），或裸 pipe
  名（自動補 `\\.\pipe\`；裸名不可含 `\` 或 `/`）。`camd`／`camctl`／`camui` 共用同一解析。

```bat
set PIPE=\\.\pipe\sviewcam-camd-test
camd.exe --dir "%LOCALAPPDATA%\sviewcam" --socket %PIPE% --uri "rtsp://192.168.1.1:554/test.264"
camctl.exe status --json --socket %PIPE%
```

> 注意：`camd --help` 的結尾說明（after_help）目前仍印 Unix socket 路徑規則；Windows 的 pipe
> 規則以本文件為準。其餘旗標以 `--help` 實際輸出為準（見文末）。

## 啟動 camui 與操作

```bat
cd /d %LOCALAPPDATA%\sviewcam-dist
camui.exe
```

- 預設連 `\\.\pipe\sviewcam-camd-<USERNAME>`；可用 `camui.exe --socket <PIPE> --output-dir .\camui-out`。
- 視窗提供：
  - 狀態與時間軸：顯示 camd 狀態、`list_segments` 段列表與滑桿；拖曳選點會向 camd 取 JPEG 預覽。
  - **截圖**按鈕：把目前選點畫面存成 JPEG 到 `--output-dir`（預設 `camui-out`，檔名
    `snapshot-<at_ms>.jpg`）。
  - **匯出**：選起訖時間（預設選點 ±5 秒）匯出 MP4，顯示進度並可取消；輸出到 `--output-dir`
    （檔名 `export-<from>-<to>.mp4`）。
  - **即時預覽／停止即時預覽**：按鈕開關，背景約每 250 ms 取一幀；`NO_FRAME` 時顯示「等待畫面」。
  - **設定：保留窗**：5／15 單選＋**套用**；背景 worker 送 `set_config`，不卡 UI；成功顯示
    「已套用」，錯誤顯示結構化錯誤碼與訊息。
- 截圖／匯出／即時預覽都由 `camd` 呼叫 `ffmpeg.exe`；本包會自動找到與 `camd.exe` 同目錄的
  `ffmpeg.exe`，不用安裝 FFmpeg 或設 `PATH`。
- 沒有相機時，只要 `camd` 已有落盤段（例如先以錄好的串流或相機錄過一段）仍可回看與匯出。

## camctl 常用命令

```bat
camctl.exe --help
camctl.exe status --json
camctl.exe list-segments --json --limit 1000
camctl.exe snapshot --ipc --at -30s -o snap.jpg --force
camctl.exe export --ipc --from -2s --to 0 -o out.mp4 --force
camctl.exe token set --token-file "%APPDATA%\sviewcam\token"
camctl.exe autostart --platform windows --data-dir "%LOCALAPPDATA%\sviewcam"
```

- 走 IPC 的子命令（`status`／`list-segments`／`snapshot --ipc`／`export --ipc`）用
  `--socket` 或 `SVCAM_SOCKET` 指定 pipe；省略時用預設 pipe。
- `export --dir`／`snapshot --dir` 的 CLI 模式直接讀磁碟，不需要 camd。
- 相對時間（`--from -3m --to 0`）以索引最後一段的 `t_end` 為基準，不是 wall clock。
- `autostart` 預設 dry-run：只印出任務 XML 路徑與 `schtasks` 命令；`--install` 才實際寫入
  `%APPDATA%\sviewcam\camd-task.xml` 並註冊工作排程。

## 設定檔與權杖檔位置

| 項目 | 路徑 |
| --- | --- |
| 設定檔 | `%APPDATA%\sviewcam\config.json`（可用 `camd --config-file` 覆寫） |
| 權杖檔 | `%APPDATA%\sviewcam\token`（`camctl token set` 預設；可用 `--token-file` 覆寫） |
| 自啟任務 XML | `%APPDATA%\sviewcam\camd-task.xml` |
| 建議錄影資料目錄 | `%LOCALAPPDATA%\sviewcam`（`camd --dir` 必填） |

Windows 的權杖檔**不強制 ACL**（只靠使用者目錄預設權限），不防同機其他使用者讀取。

## 授權

本包包含第三方 FFmpeg 二進位（GPLv3），來源與對應原始碼附件見 `THIRD_PARTY_NOTICES.txt`；
GPLv3 全文見 `FFmpeg-LICENSE.txt`。與 Release 同位置另有兩個原始碼附件：
`ffmpeg-source-gffe6cbcbb3.tar.gz` 與 `ffmpeg-build-scripts-autobuild-2026-12-16-13-58.tar.gz`。

## 未驗清單

本預覽包以 Windows CI 的合成 H.264 串流做 headless smoke（`camd-replay` → `camd` →
`camctl` → `camui --headless` → `camctl export` → `ffprobe`），以下項目**尚未驗證**：

- Windows GUI 實窗渲染與點擊（`camui` 視窗、texture 上傳、按鈕與滑桿互動）— CI 無顯示器，
  只跑 `camui --headless`。
- 真機相機（SViewWifi）連線、權杖與 RTP 實流。
- GUI 即時預覽（`live_frame`）的實際畫面與手感。
- 設定持久化在 Windows 上的自動化測試（路徑與原子替換已實作，但 `retain_config` 為 Unix-only）。
- Windows 權杖檔 ACL（未強制）。
- Ctrl-C／關閉 console 的關機路徑（`SetConsoleCtrlHandler` 沒有自動化測試）。
- `camui --headless --live-ms` 與 `--set-retain` 在 Windows 上未納入自動化。
- macOS 不在本包範圍。

## 疑難排解

- **camd 啟動即退出，訊息「camd 已在執行」**：`--dir` 下的 `camd.lock` 顯示已有 camd 在跑；
  先結束舊的 `camd.exe`，或確認 stale lock（pid 不存在）後重試。
- **camctl 連不上**：確認 `camd.exe` 正在跑，且 `--socket`／`SVCAM_SOCKET` 與 camd 的 pipe 名相同；
  預設 pipe 含目前使用者的 `USERNAME`。
- **截圖／匯出失敗找不到 ffmpeg**：確認 `ffmpeg.exe` 與 `camd.exe` 在同一個資料夾（或設
  `CAMD_ACC_FFMPEG`／`PATH`）。
- **camui 顯示「目前沒有任何可回看的段」**：`camd` 尚未錄到閉合段；等相機開始錄影，或檢查
  `camctl.exe list-segments --json`。

## 完整 `--help`（Windows runner 實際輸出）

以下由 Windows CI 以打包內 exe 實跑擷取（`camd.exe --help`、`camctl.exe --help`、`camui.exe --help`）。

### camd.exe --help

```text
SViewCam 常駐服務（M3 切片 1）

Usage: camd.exe [OPTIONS] --dir <DIR>

Options:
      --dir <DIR>
          錄影資料目錄（段檔與 index.sqlite）
      --socket <SOCKET>
          控制 socket 路徑（預設依 SVCAM_SOCKET／XDG_RUNTIME_DIR／HOME 解析）
      --uri <URI>
          RTSP URI [default: rtsp://192.168.1.1:554/test.264]
      --token-env <TOKEN_ENV>
          讀取 SViewWifi 權杖的環境變數名稱（權杖不進日誌；與 --token-file 不可同時指定）
      --token-file <TOKEN_FILE>
          從 0600 權杖檔讀取 SViewWifi 權杖（與 --token-env 不可同時指定）
      --retain-minutes <RETAIN_MINUTES>
          保留窗分鐘數（預設 5，上限 15）
      --config-file <CONFIG_FILE>
          設定檔路徑（預設 `<config>/sviewcam/config.json`；無 HOME/XDG 時不持久化）
      --width <WIDTH>
          寫進 MKV 的視訊寬 [default: 2560]
      --height <HEIGHT>
          寫進 MKV 的視訊高 [default: 1440]
      --ffmpeg <FFMPEG>
          export／snapshot 用的 ffmpeg（未給時依平台解析：Windows 先看 CAMD_ACC_FFMPEG、同目錄 ffmpeg.exe，再找 PATH）
  -h, --help
          Print help
  -V, --version
          Print version

控制 socket：--socket > $SVCAM_SOCKET > $XDG_RUNTIME_DIR/sviewcam/camd.sock
> $HOME/.local/state/sviewcam/camd.sock；協議 v1（status／list_segments／ping／export／snapshot／subscribe／cancel）。
```

### camctl.exe --help

```text
SViewCam 片段匯出與截圖（M2）

Usage: camctl.exe <COMMAND>

Commands:
  export         把錄影緩衝的指定範圍匯出成 MP4（-c copy，不重編碼）
  snapshot       從錄影緩衝取指定時間的畫面成 JPEG
  status         問 camd 的狀態（相機、錄影、索引筆數）
  list-segments  列出 camd 索引內的段
  token          保管 SViewWifi 權杖（0600 權杖檔；不從參數讀、不印出內容）
  autostart      產生／安裝三平台使用者層自啟（預設 dry-run，只印路徑、命令與範本）
  help           Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version

相對時間以錄影索引最後一段的 t_end 為基準；例如 --from -3m --to -1m。
```

### camui.exe --help

```text
SViewCam 桌面介面：時間軸回看、截圖與匯出

Usage: camui.exe [OPTIONS]

Options:
      --socket <SOCKET>          camd 控制 socket（省略時依 SVCAM_SOCKET → XDG_RUNTIME_DIR → HOME 解析）
      --output-dir <OUTPUT_DIR>  輸出目錄（snapshot／匯出預設路徑） [default: camui-out]
      --headless                 不開視窗，只跑一次 controller 路徑並輸出固定 JSON（CI／退出測試用）
      --at-ms <AT_MS>            headless：要截圖／匯出的時間點（串流毫秒；省略或 ≥ last_ms 時取 last_ms - 1）
      --export                   headless：改跑匯出模式
      --from-ms <FROM_MS>        headless 匯出起點（串流毫秒；省略＝選點±5s 的起點）
      --to-ms <TO_MS>            headless 匯出終點（串流毫秒；省略＝選點±5s 的終點）
      --output <OUTPUT>          headless：明確指定輸出檔（預設依 snapshot／export 命名規則）
      --force                    覆蓋既有輸出檔
      --live-ms <LIVE_MS>        headless：跑即時預覽模式，持續指定毫秒（每 250 ms 取一幀，固定頂層鍵 live）
      --set-retain <SET_RETAIN>  headless：設定執行期保留窗分鐘數（只接受 5 或 15；固定頂層鍵 config）
  -h, --help                     Print help
  -V, --version                  Print version
```
