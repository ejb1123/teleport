/* D3D11VA -> shared NV12 -> SDL's native NV12 texture. The two devices
 * retain separate immediate contexts. Only the UI thread touches SDL's
 * single-threaded device, and the decoder context uses FFmpeg's lock. */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <stdlib.h>
#include <d3d11_1.h>
#include <dxgi1_2.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>

typedef struct {
    ID3D11Texture2D *write, *read;
    IDXGIKeyedMutex *producer, *consumer;
    ID3D11DeviceContext *render_context;
    ID3D11Device *decoder, *renderer;
    UINT width, height;
} Bridge;

typedef struct {
    UINT (*properties)(void *);
    void *(*pointer)(UINT, const char *, void *);
    Bridge bridge;
} Presenter;

/* The Windows package uses sdl2-compat, which forwards SDL3 objects.
 * Resolve only an already loaded SDL3 and verify renderer identity before
 * treating a texture as SDL3. Native SDL2 continues using ordinary upload. */
Presenter *tp_d3d11_new(UINT window_id, void *renderer) {
    HMODULE sdl = GetModuleHandleW(L"SDL3.dll");
    if (!sdl) return NULL;
    void *(*window_by_id)(UINT) = (void *)GetProcAddress(sdl, "SDL_GetWindowFromID");
    void *(*get_renderer)(void *) = (void *)GetProcAddress(sdl, "SDL_GetRenderer");
    if (!window_by_id || !get_renderer) return NULL;
    void *window = window_by_id(window_id);
    if (!window || !renderer || get_renderer(window) != renderer) return NULL;
    Presenter *p = calloc(1, sizeof(*p));
    if (!p) return NULL;
    p->properties = (void *)GetProcAddress(sdl, "SDL_GetTextureProperties");
    p->pointer = (void *)GetProcAddress(sdl, "SDL_GetPointerProperty");
    if (!p->properties || !p->pointer) {
        free(p);
        return NULL;
    }
    return p;
}

static void clear_bridge(Bridge *b) {
    if (b->render_context) ID3D11DeviceContext_Release(b->render_context);
    if (b->consumer) IDXGIKeyedMutex_Release(b->consumer);
    if (b->producer) IDXGIKeyedMutex_Release(b->producer);
    if (b->read) ID3D11Texture2D_Release(b->read);
    if (b->write) ID3D11Texture2D_Release(b->write);
    *b = (Bridge){0};
}

void tp_d3d11_free(Presenter *p) {
    clear_bridge(&p->bridge);
    free(p);
}

#define TRY(op) do { hr = (op); if (hr != S_OK) goto done; } while (0)
static HRESULT create_bridge(Bridge *b, ID3D11Device *decoder, ID3D11Device *renderer,
                             UINT width, UINT height) {
    HRESULT hr;
    IDXGIResource1 *resource = NULL;
    ID3D11Device1 *device = NULL;
    HANDLE handle = NULL;
    clear_bridge(b);
    D3D11_TEXTURE2D_DESC desc = {
        .Width = width, .Height = height, .MipLevels = 1, .ArraySize = 1,
        .Format = DXGI_FORMAT_NV12, .SampleDesc = {.Count = 1},
        .Usage = D3D11_USAGE_DEFAULT, .BindFlags = D3D11_BIND_SHADER_RESOURCE,
        .MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    };
    TRY(ID3D11Device_CreateTexture2D(decoder, &desc, NULL, &b->write));
    TRY(ID3D11Texture2D_QueryInterface(b->write, &IID_IDXGIResource1, (void **)&resource));
    TRY(IDXGIResource1_CreateSharedHandle(resource, NULL,
        DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE, NULL, &handle));
    TRY(ID3D11Device_QueryInterface(renderer, &IID_ID3D11Device1, (void **)&device));
    TRY(ID3D11Device1_OpenSharedResource1(device, handle, &IID_ID3D11Texture2D, (void **)&b->read));
    TRY(ID3D11Texture2D_QueryInterface(b->write, &IID_IDXGIKeyedMutex, (void **)&b->producer));
    TRY(ID3D11Texture2D_QueryInterface(b->read, &IID_IDXGIKeyedMutex, (void **)&b->consumer));
    ID3D11Device_GetImmediateContext(renderer, &b->render_context);
    /* Both texture references keep their creating devices alive. */
    b->decoder = decoder;
    b->renderer = renderer;
    b->width = width;
    b->height = height;
done:
    if (device) ID3D11Device1_Release(device);
    if (handle) CloseHandle(handle);
    if (resource) IDXGIResource1_Release(resource);
    if (hr != S_OK) clear_bridge(b);
    return hr;
}
#undef TRY

HRESULT tp_d3d11_copy(Presenter *p, const AVFrame *frame, void *texture) {
    if (!frame || frame->format != AV_PIX_FMT_D3D11 || !frame->hw_frames_ctx ||
        !frame->data[0] || !texture || frame->width <= 0 || frame->height <= 0 ||
        (frame->width | frame->height) & 1 || frame->color_range == AVCOL_RANGE_JPEG ||
        (frame->colorspace != AVCOL_SPC_BT709 && frame->colorspace != AVCOL_SPC_UNSPECIFIED))
        return E_INVALIDARG;
    AVHWFramesContext *frames = (void *)frame->hw_frames_ctx->data;
    if (frames->sw_format != AV_PIX_FMT_NV12 ||
        frames->device_ctx->type != AV_HWDEVICE_TYPE_D3D11VA) return E_INVALIDARG;
    AVD3D11VADeviceContext *hw = frames->device_ctx->hwctx;
    ID3D11Texture2D *source = (void *)frame->data[0];
    uintptr_t slice = (uintptr_t)frame->data[1];
    ID3D11Texture2D *target = p->pointer(p->properties(texture), "SDL.texture.d3d11.texture", NULL);
    if (!target) return E_NOINTERFACE;
    D3D11_TEXTURE2D_DESC src, dst;
    ID3D11Texture2D_GetDesc(source, &src);
    ID3D11Texture2D_GetDesc(target, &dst);
    if (src.Format != DXGI_FORMAT_NV12 || dst.Format != src.Format ||
        src.Width < dst.Width || src.Height < dst.Height || slice >= src.ArraySize ||
        src.MipLevels != 1 || src.SampleDesc.Count != 1 || dst.SampleDesc.Count != 1 ||
        dst.Width != (UINT)frame->width || dst.Height != (UINT)frame->height ||
        dst.Usage != D3D11_USAGE_DEFAULT || dst.ArraySize != 1 || dst.MipLevels != 1)
        return E_INVALIDARG;

    Bridge *b = &p->bridge;
    ID3D11Device *renderer = NULL;
    ID3D11Texture2D_GetDevice(target, &renderer);
    HRESULT hr = S_OK;
    if (b->decoder != hw->device || b->renderer != renderer ||
        b->width != dst.Width || b->height != dst.Height)
        hr = create_bridge(b, hw->device, renderer, dst.Width, dst.Height);
    ID3D11Device_Release(renderer);
    if (hr != S_OK) return hr;

    /* AcquireSync also returns nonnegative WAIT_TIMEOUT or WAIT_ABANDONED.
     * Never read stale pixels or block the window indefinitely on device loss. */
    hr = IDXGIKeyedMutex_AcquireSync(b->producer, 0, 16);
    if (hr != S_OK) return hr;
    D3D11_BOX visible = {0, 0, 0, dst.Width, dst.Height, 1};
    hw->lock(hw->lock_ctx);
    ID3D11DeviceContext_CopySubresourceRegion(hw->device_context, (ID3D11Resource *)b->write,
        0, 0, 0, 0, (ID3D11Resource *)source, (UINT)slice, &visible);
    ID3D11DeviceContext_Flush(hw->device_context);
    hw->unlock(hw->lock_ctx);
    hr = IDXGIKeyedMutex_ReleaseSync(b->producer, 1);
    if (hr != S_OK) return hr;
    hr = IDXGIKeyedMutex_AcquireSync(b->consumer, 1, 16);
    if (hr != S_OK) return hr;
    ID3D11DeviceContext_CopyResource(b->render_context, (ID3D11Resource *)target,
                                    (ID3D11Resource *)b->read);
    ID3D11DeviceContext_Flush(b->render_context);
    hr = IDXGIKeyedMutex_ReleaseSync(b->consumer, 0);
    if (hr != S_OK) return hr;
    hr = ID3D11Device_GetDeviceRemovedReason(hw->device);
    return hr == S_OK ? ID3D11Device_GetDeviceRemovedReason(b->renderer) : hr;
}
