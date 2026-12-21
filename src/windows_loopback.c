/* Session-scoped system playback capture. Never open an eCapture device.
 * Open, read and release all COM interfaces on the same worker thread. */
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <opus.h>
#include <stdlib.h>
#include <string.h>

enum { SAMPLES = 480, CAPACITY = SAMPLES * 6 };
struct tp_loopback {
    IAudioClient *client;
    IAudioCaptureClient *capture;
    OpusEncoder *encoder;
    unsigned queued;
    opus_int16 pcm[CAPACITY * 2];
};

void tp_win_loopback_close(struct tp_loopback *s) {
    if (!s) return;
    if (s->client) IAudioClient_Stop(s->client);
    if (s->capture) IAudioCaptureClient_Release(s->capture);
    if (s->client) IAudioClient_Release(s->client);
    if (s->encoder) opus_encoder_destroy(s->encoder);
    free(s);
    CoUninitialize();
}

HRESULT tp_win_loopback_open(struct tp_loopback **result) {
    *result = NULL;
    struct tp_loopback *s = calloc(1, sizeof(*s));
    if (!s) return E_OUTOFMEMORY;
    HRESULT hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(hr)) { free(s); return hr; }
    IMMDeviceEnumerator *devices = NULL;
    IMMDevice *output = NULL;
    hr = CoCreateInstance(&CLSID_MMDeviceEnumerator, NULL, CLSCTX_ALL,
                          &IID_IMMDeviceEnumerator, (void **)&devices);
    if (FAILED(hr)) goto done;
    hr = IMMDeviceEnumerator_GetDefaultAudioEndpoint(devices, eRender, eMultimedia, &output);
    if (FAILED(hr)) goto done;
    hr = IMMDevice_Activate(output, &IID_IAudioClient, CLSCTX_ALL, NULL, (void **)&s->client);
    if (FAILED(hr)) goto done;
    /* Let the shared audio engine downmix and resample its native mix. */
    WAVEFORMATEX pcm = { WAVE_FORMAT_PCM, 2, 48000, 48000 * 4, 4, 16, 0 };
    DWORD flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM |
                  AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    hr = IAudioClient_Initialize(s->client, AUDCLNT_SHAREMODE_SHARED, flags,
                                 300000, 0, &pcm, NULL);
    if (FAILED(hr)) goto done;
    hr = IAudioClient_GetService(s->client, &IID_IAudioCaptureClient, (void **)&s->capture);
    if (FAILED(hr)) goto done;
    int status;
    s->encoder = opus_encoder_create(48000, 2, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &status);
    if (!s->encoder || opus_encoder_ctl(s->encoder, OPUS_SET_BITRATE(128000)) != OPUS_OK) {
        hr = E_FAIL;
        goto done;
    }
    hr = IAudioClient_Start(s->client);
done:
    if (output) IMMDevice_Release(output);
    if (devices) IMMDeviceEnumerator_Release(devices);
    if (FAILED(hr)) tp_win_loopback_close(s);
    else *result = s;
    return hr;
}

/* Length zero means the audio engine has no complete packet yet. */
HRESULT tp_win_loopback_read(struct tp_loopback *s, unsigned char *packet, int capacity, int *length) {
    *length = 0;
    if (s->queued < SAMPLES) {
        BYTE *data = NULL;
        UINT32 count = 0;
        DWORD flags = 0;
        HRESULT hr = IAudioCaptureClient_GetBuffer(s->capture, &data, &count, &flags, NULL, NULL);
        if (hr == AUDCLNT_S_BUFFER_EMPTY) return S_OK;
        if (FAILED(hr)) return hr;
        if (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) s->queued = 0;
        if (count > CAPACITY - s->queued) s->queued = 0;
        unsigned take = count > CAPACITY ? CAPACITY : count;
        opus_int16 *dst = s->pcm + 2 * s->queued;
        if (flags & AUDCLNT_BUFFERFLAGS_SILENT) memset(dst, 0, take * 4);
        else if (data) memcpy(dst, data + (size_t)(count - take) * 4, take * 4);
        else take = 0;
        s->queued += take;
        hr = IAudioCaptureClient_ReleaseBuffer(s->capture, count);
        if (FAILED(hr)) return hr;
    }
    if (s->queued < SAMPLES) return S_OK;
    *length = opus_encode(s->encoder, s->pcm, SAMPLES, packet, capacity);
    if (*length < 0) return E_FAIL;
    s->queued -= SAMPLES;
    memmove(s->pcm, s->pcm + 2 * SAMPLES, s->queued * 4);
    return S_OK;
}
