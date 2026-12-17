## SViewCam Windows x86_64 preview — v0.1.0-windows.1

SViewCam 的第一個 Windows x86_64 預覽版（prerelease）。

### 內容

- `camui.exe`：桌面介面（時間軸、截圖、匯出、即時預覽、保留窗設定）
- `camd.exe`：常駐錄影服務（RTSP → MKV 段＋SQLite 索引）
- `camctl.exe`：命令列工具（status／list-segments／snapshot／export／token／autostart）
- `ffmpeg.exe`、`ffprobe.exe`：BtbN/FFmpeg-Builds `autobuild-2026-12-16-13-58`，
  FFmpeg `n8.1.4-41-gffe6cbcbb3`，GPLv3，未修改原樣轉散布
- `README-Windows.md`、`THIRD_PARTY_NOTICES.txt`、`FFmpeg-LICENSE.txt`

### 下載與驗證

- 下載 `sviewcam-windows-x86_64.zip` 與 `SHA256SUMS.txt`。
- PowerShell：`(Get-FileHash .\sviewcam-windows-x86_64.zip -Algorithm SHA256).Hash.ToLower()`
  應與 `SHA256SUMS.txt` 相同。
- 本包未簽章：SmartScreen／防毒提示時請先核對 SHA256。

### GPLv3 對應原始碼附件（與本 Release 同位置）

- `ffmpeg-source-gffe6cbcbb3.tar.gz`：
  https://github.com/FFmpeg/FFmpeg/archive/ffe6cbcbb34c2e352d18ca16b998e4887354a418.tar.gz
  （FFmpeg commit `ffe6cbcbb34c2e352d18ca16b998e4887354a418`；`g` 是 git describe 前綴）
- `ffmpeg-build-scripts-autobuild-2026-12-16-13-58.tar.gz`：
  https://github.com/FFmpeg-Builds/FFmpeg-Builds/archive/refs/tags/autobuild-2026-12-16-13-58.tar.gz

### 快速開始

1. 解壓縮 zip 到資料夾。
2. `camd.exe --dir "%LOCALAPPDATA%\sviewcam" --uri rtsp://<相機 IP>:554/test.264`
3. `camui.exe`

詳細參數、pipe 名、ffmpeg 位置與未驗清單見 `README-Windows.md`。

### 已知未驗

Windows GUI 實窗渲染與點擊、真機相機、GUI 即時預覽、設定持久化、token ACL、Ctrl-C 關機路徑。
本版以合成 H.264 串流在 Windows CI 做 headless smoke（camd → camctl → camui → ffprobe），
未做 Windows 實機相機或 GUI 驗證；macOS／Unix 不在本 release 範圍。
