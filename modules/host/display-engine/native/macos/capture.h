#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

// Separate the sample receiver from opening a desktop. The test fixture
// can exercise the real delegate without permission or a running SCStream.
API_AVAILABLE(macos(12.3))
@interface VSDesktopCapture : NSObject <SCStreamDelegate, SCStreamOutput>
+ (NSString *)frameStatusKey;
- (instancetype)initWithWidth:(uint32_t)width height:(uint32_t)height;
@end
