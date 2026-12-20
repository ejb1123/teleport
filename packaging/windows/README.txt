Teleport for Windows (client)
=============================

Unzip anywhere and run teleport.exe. With no arguments it opens the
launcher; from a terminal:

  teleport.exe doctor
  teleport.exe pair desktop.local:4443
  teleport.exe client desktop.local:4443

Experimental client for Windows 10 or 11, x86-64. Hosting is Linux-only. Saved desktops and
credentials live in %APPDATA%\Teleport, readable only by your account.

H.264, HEVC and AV1 video use FFmpeg: D3D11VA (any GPU), then NVDEC, then DXVA2,
then software. Audio plays through SDL (WASAPI). Keyboard capture uses SDL's
low-level keyboard hook, so Alt+Tab and the Windows key reach the remote
desktop while the window has focus; Ctrl+Alt+Del always stays local.

The executable and DLLs are not code-signed yet: SmartScreen warns on first
start ("More info", "Run anyway").

Licences: Teleport, SDL, SDL_ttf, FreeType, Opus, dav1d, FFmpeg, the MinGW-w64 runtime and DejaVu fonts, each under its own
licence; see docs/windows.md in the source tree.
