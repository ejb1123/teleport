// ScreenCaptureKit playback only. This observer never creates a microphone
// source and only requests the system-audio stream output.
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <AudioToolbox/AudioToolbox.h>
#import <dispatch/dispatch.h>
#include <gst/app/gstappsrc.h>
#include <string.h>

API_AVAILABLE(macos(13.0))
@interface TPSystemAudio : NSObject <SCStreamOutput, SCStreamDelegate> {
    GstAppSrc *_source;
}
@property(nonatomic, strong) SCStream *stream;
- (instancetype)initWithSource:(GstAppSrc *)source;
- (void)stop;
@end

@implementation TPSystemAudio
- (instancetype)initWithSource:(GstAppSrc *)source {
    if ((self = [super init])) {
        _source = gst_object_ref(source);
    }
    return self;
}
- (void)dealloc {
    if (_source) gst_object_unref(_source);
}
- (void)stop {
    SCStream *stream = self.stream;
    self.stream = nil;
    [stream removeStreamOutput:self type:SCStreamOutputTypeAudio error:NULL];
    [stream stopCaptureWithCompletionHandler:nil];
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    (void)error;
    gst_app_src_end_of_stream(_source);
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeAudio || !CMSampleBufferDataIsReady(sample)) return;
    CMItemCount count = CMSampleBufferGetNumSamples(sample);
    if (count <= 0) return;
    CMAudioFormatDescriptionRef desc = CMSampleBufferGetFormatDescription(sample);
    const AudioStreamBasicDescription *fmt =
        desc ? CMAudioFormatDescriptionGetStreamBasicDescription(desc) : NULL;
    if (!fmt || fmt->mFormatID != kAudioFormatLinearPCM || fmt->mSampleRate != 48000 ||
        !(fmt->mFormatFlags & kAudioFormatFlagIsFloat) || fmt->mBitsPerChannel != 32 ||
        fmt->mChannelsPerFrame != 2 || count > 48000) {
        gst_app_src_end_of_stream(_source);
        return;
    }
    // One interleaved or two non-interleaved float buffers. Retain the
    // underlying block only until the sample has been copied to GStreamer.
    struct {
        AudioBufferList list;
        AudioBuffer second;
    } storage = {0};
    AudioBufferList *list = &storage.list;
    CMBlockBufferRef block = NULL;
    OSStatus status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample, NULL, list, sizeof(storage), NULL, NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &block);
    size_t plane = (size_t)count * sizeof(float);
    int planar = (fmt->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    if (status || list->mNumberBuffers != (planar ? 2u : 1u) ||
        !list->mBuffers[0].mData || list->mBuffers[0].mDataByteSize < plane * (planar ? 1 : 2) ||
        (planar && (!storage.second.mData || storage.second.mDataByteSize < plane))) {
        if (block) CFRelease(block);
        gst_app_src_end_of_stream(_source);
        return;
    }
    GstBuffer *buffer = gst_buffer_new_allocate(NULL, plane * 2, NULL);
    GstMapInfo map;
    if (buffer && gst_buffer_map(buffer, &map, GST_MAP_WRITE)) {
        if (planar) {
            const float *left = list->mBuffers[0].mData;
            const float *right = storage.second.mData;
            float *dest = (float *)map.data;
            for (CMItemCount i = 0; i < count; ++i) {
                dest[i * 2] = left[i];
                dest[i * 2 + 1] = right[i];
            }
        } else {
            memcpy(map.data, list->mBuffers[0].mData, plane * 2);
        }
        gst_buffer_unmap(buffer, &map);
        GST_BUFFER_DURATION(buffer) = gst_util_uint64_scale(count, GST_SECOND, 48000);
        gst_app_src_push_buffer(_source, buffer); // transfers ownership
    } else if (buffer) {
        gst_buffer_unref(buffer);
    }
    if (block) CFRelease(block);
}
@end

// Called on an independent blocking thread. Completion handlers retain
// their own state if a permission check or stream startup times out.
void *tp_mac_loopback_open(void *source, int32_t *error) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            __block SCDisplay *display = nil;
            __block NSError *failure = nil;
            dispatch_semaphore_t ready = dispatch_semaphore_create(0);
            [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                onScreenWindowsOnly:YES completionHandler:^(SCShareableContent *content, NSError *err) {
                    display = content.displays.firstObject;
                    failure = err;
                    dispatch_semaphore_signal(ready);
                }];
            if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC))) {
                *error = -2;
                return NULL;
            }
            if (!display || failure) {
                *error = failure ? (int32_t)failure.code : -3;
                return NULL;
            }
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            SCStreamConfiguration *config = [[SCStreamConfiguration alloc] init];
            config.capturesAudio = YES;
            config.excludesCurrentProcessAudio = YES;
            config.sampleRate = 48000;
            config.channelCount = 2;
            // AVFoundation already captures video. Never request screen output.
            config.width = 2;
            config.height = 2;
            config.minimumFrameInterval = CMTimeMake(1, 1);
            TPSystemAudio *observer = [[TPSystemAudio alloc] initWithSource:source];
            SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:observer];
            dispatch_queue_t queue = dispatch_queue_create("dev.teleport.system-audio", DISPATCH_QUEUE_SERIAL);
            NSError *attachError = nil;
            if (![stream addStreamOutput:observer type:SCStreamOutputTypeAudio
                     sampleHandlerQueue:queue error:&attachError]) {
                *error = attachError ? (int32_t)attachError.code : -4;
                return NULL;
            }
            observer.stream = stream;
            [stream startCaptureWithCompletionHandler:^(NSError *err) {
                failure = err;
                dispatch_semaphore_signal(ready);
            }];
            if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC))) {
                *error = -5;
                [observer stop];
                return NULL;
            }
            if (failure) {
                *error = (int32_t)failure.code;
                [observer stop];
                return NULL;
            }
            return (__bridge_retained void *)observer;
        }
        *error = -1;
        return NULL;
    }
}

void tp_mac_loopback_close(void *handle) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            TPSystemAudio *observer = (__bridge_transfer TPSystemAudio *)handle;
            [observer stop];
        }
    }
}
