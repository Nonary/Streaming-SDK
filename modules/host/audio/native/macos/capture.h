#import <CoreMedia/CoreMedia.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

// The offscreen tests feed Core Media samples to the same delegate as a
// live desktop. Constructing a receiver alone never enumerates any content.
API_AVAILABLE(macos(13.0))
@interface VSDesktopAudio : NSObject <SCStreamDelegate, SCStreamOutput>
- (instancetype)initWithFrames:(uint32_t)frames;
@end
