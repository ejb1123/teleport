/* Primary display capture for the Windows host. GDI handles and
 * the software colour converter live exclusively on the capture thread. */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <libswscale/swscale.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

struct win_capture {
    HDC screen, dc;
    HBITMAP bitmap;
    HGDIOBJ saved;
    uint8_t *pixels;
    int width, height;
    struct SwsContext *convert;
};

void tp_win_capture_close(struct win_capture *c) {
    if (!c) return;
    if (c->saved && c->saved != HGDI_ERROR) SelectObject(c->dc, c->saved);
    if (c->bitmap) DeleteObject(c->bitmap);
    if (c->dc) DeleteDC(c->dc);
    if (c->screen) ReleaseDC(NULL, c->screen);
    sws_freeContext(c->convert);
    free(c);
}

void tp_win_display_size(int *width, int *height) {
    /* This worker owns no windows. Capture physical pixels at any UI scale. */
    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    *width = GetSystemMetrics(SM_CXSCREEN);
    *height = GetSystemMetrics(SM_CYSCREEN);
}

struct win_capture *tp_win_capture_open(int width, int height) {
    struct win_capture *c = calloc(1, sizeof(*c));
    if (!c) return NULL;
    c->width = width;
    c->height = height;
    c->screen = GetDC(NULL);
    if (!c->screen) goto fail;
    c->dc = CreateCompatibleDC(c->screen);
    if (!c->dc) goto fail;
    BITMAPINFO info = {0};
    info.bmiHeader.biSize = sizeof(info.bmiHeader);
    info.bmiHeader.biWidth = width;
    info.bmiHeader.biHeight = -height; /* top-down */
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = BI_RGB;
    void *bits = NULL;
    c->bitmap = CreateDIBSection(c->screen, &info, DIB_RGB_COLORS, &bits, NULL, 0);
    if (!c->bitmap || !bits) goto fail;
    c->pixels = bits;
    c->saved = SelectObject(c->dc, c->bitmap);
    if (!c->saved || c->saved == HGDI_ERROR) goto fail;
    c->convert = sws_getContext(width, height, AV_PIX_FMT_BGRA,
                                width, height, AV_PIX_FMT_NV12,
                                SWS_BILINEAR, NULL, NULL, NULL);
    const int *matrix = sws_getCoefficients(SWS_CS_ITU709);
    if (!c->convert || sws_setColorspaceDetails(c->convert, matrix, 1, matrix, 0,
                                                0, 1 << 16, 1 << 16) < 0) goto fail;
    return c;
fail:
    tp_win_capture_close(c);
    return NULL;
}

int tp_win_capture_read(struct win_capture *c, uint8_t *data, size_t len) {
    int w = c->width, h = c->height;
    if (len < (size_t)w * h * 3 / 2 ||
        (GetSystemMetrics(SM_CXSCREEN) & ~1) != w ||
        (GetSystemMetrics(SM_CYSCREEN) & ~1) != h) return 0;
    if (!BitBlt(c->dc, 0, 0, w, h, c->screen, 0, 0, SRCCOPY | CAPTUREBLT)) return 0;
    CURSORINFO cursor = {0};
    cursor.cbSize = sizeof(cursor);
    ICONINFO icon;
    if (GetCursorInfo(&cursor) && (cursor.flags & CURSOR_SHOWING) &&
        GetIconInfo(cursor.hCursor, &icon)) {
        DrawIconEx(c->dc, cursor.ptScreenPos.x - (int)icon.xHotspot,
                   cursor.ptScreenPos.y - (int)icon.yHotspot, cursor.hCursor,
                   0, 0, 0, NULL, DI_NORMAL);
        if (icon.hbmMask) DeleteObject(icon.hbmMask);
        if (icon.hbmColor) DeleteObject(icon.hbmColor);
    }
    if (!GdiFlush()) return 0;
    const uint8_t *src[4] = {c->pixels};
    int stride[4] = {w * 4};
    uint8_t *dst[4] = {data, data + (size_t)w * h};
    int pitch[4] = {w, w};
    return sws_scale(c->convert, src, stride, 0, h, dst, pitch) == h;
}

/* Only called by a locally enabled, authenticated Windows input session.
 * SendInput observes normal Windows integrity and secure-desktop boundaries. */
int tp_win_key(uint16_t scan, uint16_t vk, int extended, int down) {
    INPUT item = {0};
    item.type = INPUT_KEYBOARD;
    item.ki.wScan = scan;
    item.ki.wVk = vk;
    item.ki.dwFlags = (vk ? 0 : KEYEVENTF_SCANCODE)
                    | (extended ? KEYEVENTF_EXTENDEDKEY : 0)
                    | (down ? 0 : KEYEVENTF_KEYUP);
    return SendInput(1, &item, sizeof(item)) == 1;
}

static int mouse_event_one(DWORD flags, LONG dx, LONG dy, DWORD data) {
    INPUT item = {0};
    item.type = INPUT_MOUSE;
    item.mi.dwFlags = flags;
    item.mi.dx = dx;
    item.mi.dy = dy;
    item.mi.mouseData = data;
    return SendInput(1, &item, sizeof(item)) == 1;
}

int tp_win_move(int x, int y, int absolute) {
    /* Omit VIRTUALDESK: this host shares only the primary display. */
    return mouse_event_one(MOUSEEVENTF_MOVE | (absolute ? MOUSEEVENTF_ABSOLUTE : 0), x, y, 0);
}

int tp_win_scroll(int amount, int horizontal) {
    return mouse_event_one(horizontal ? MOUSEEVENTF_HWHEEL : MOUSEEVENTF_WHEEL,
                           0, 0, (DWORD)amount);
}

int tp_win_button(int button, int down) {
    DWORD flags, data = 0;
    switch (button) {
    case 1: flags = down ? MOUSEEVENTF_LEFTDOWN : MOUSEEVENTF_LEFTUP; break;
    case 2: flags = down ? MOUSEEVENTF_MIDDLEDOWN : MOUSEEVENTF_MIDDLEUP; break;
    case 3: flags = down ? MOUSEEVENTF_RIGHTDOWN : MOUSEEVENTF_RIGHTUP; break;
    case 8: case 9:
        flags = down ? MOUSEEVENTF_XDOWN : MOUSEEVENTF_XUP;
        data = button == 8 ? XBUTTON1 : XBUTTON2;
        break;
    default: return 0;
    }
    return mouse_event_one(flags, 0, 0, data);
}

/* Text-only, explicit clipboard requests. Never scan a clipboard allocation
 * beyond its actual size, even when another program omitted the terminator. */
int tp_win_clipboard_read(uint16_t *dst, size_t capacity) {
    if (!OpenClipboard(NULL)) return -1;
    int result = -1;
    HANDLE handle = GetClipboardData(CF_UNICODETEXT);
    if (handle) {
        size_t units = GlobalSize(handle) / sizeof(uint16_t);
        const uint16_t *src = GlobalLock(handle);
        if (src) {
            size_t n = 0;
            while (n < units && n < capacity && src[n]) n++;
            if (n < units && n < capacity) {
                memcpy(dst, src, n * sizeof(uint16_t));
                result = (int)n;
            } else {
                result = -2;
            }
            GlobalUnlock(handle);
        }
    }
    CloseClipboard();
    return result;
}

int tp_win_clipboard_write(const uint16_t *src, size_t units) {
    /* EmptyClipboard assigns ownership to the window passed to OpenClipboard.
     * A null owner can cause SetClipboardData to fail. */
    HWND owner = CreateWindowExW(0, L"STATIC", L"", 0, 0, 0, 0, 0, HWND_MESSAGE,
                                 NULL, GetModuleHandleW(NULL), NULL);
    if (!owner) return 0;
    size_t bytes = units * sizeof(uint16_t);
    HGLOBAL block = GlobalAlloc(GMEM_MOVEABLE, bytes);
    int ok = 0;
    if (block) {
        void *dst = GlobalLock(block);
        if (dst) {
            memcpy(dst, src, bytes);
            GlobalUnlock(block);
            if (OpenClipboard(owner)) {
                if (EmptyClipboard() && SetClipboardData(CF_UNICODETEXT, block))
                    ok = 1; /* Windows now owns the allocation. */
                CloseClipboard();
            }
        }
        if (!ok) GlobalFree(block);
    }
    DestroyWindow(owner);
    return ok;
}
