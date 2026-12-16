// The iOS native glue — the mirror of Android's Java bridge (AnarchiaActivity / CamCapture /
// CheckJob). Each `anarchia_ios_*` function is the iOS twin of a Java method the Rust `platform`
// layer calls. Strings and byte buffers returned to Rust are malloc'd (strdup/malloc) and freed by
// Rust through `anarchia_ios_free`.
//
// NOTE: first-cut native code. It compiles and runs on a Mac/device (Codemagic); expect to refine it
// against the first real build. It cannot be compiled or tested from the Windows dev machine.
#import <UIKit/UIKit.h>
#import <UserNotifications/UserNotifications.h>
#import <AVFoundation/AVFoundation.h>
#import <WebKit/WebKit.h>
#import <PhotosUI/PhotosUI.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>

// ---- lifecycle (defined in the anarchia-ios static library) ----
extern void anarchia_ios_foreground(void);
extern void anarchia_ios_background(void);

static char *dupstr(NSString *s) { return s ? strdup([s UTF8String]) : NULL; }
static NSString *documentsDir(void) {
    return [NSSearchPathForDirectoriesInDomains(NSDocumentDirectory, NSUserDomainMask, YES) firstObject];
}
static UIViewController *topVC(void) {
    UIWindow *key = nil;
    for (UIWindow *w in UIApplication.sharedApplication.windows) { if (w.isKeyWindow) { key = w; break; } }
    if (!key && UIApplication.sharedApplication.windows.count) key = UIApplication.sharedApplication.windows.firstObject;
    UIViewController *vc = key.rootViewController;
    while (vc.presentedViewController) vc = vc.presentedViewController;
    return vc;
}

// Freed from Rust (anarchia_ios_free): both strdup'd strings and malloc'd frame buffers.
void anarchia_ios_free(void *p) { if (p) free(p); }

// ================= lifecycle + notifications =================

@interface AnarchiaGlue : NSObject
@end
@implementation AnarchiaGlue
+ (instancetype)shared {
    static AnarchiaGlue *g; static dispatch_once_t once;
    dispatch_once(&once, ^{ g = [AnarchiaGlue new]; });
    return g;
}
- (void)didBecomeActive:(NSNotification *)n { anarchia_ios_foreground(); }
- (void)didEnterBackground:(NSNotification *)n { anarchia_ios_background(); }
@end

void anarchia_glue_install(void) {
    AnarchiaGlue *g = [AnarchiaGlue shared];
    NSNotificationCenter *c = [NSNotificationCenter defaultCenter];
    [c addObserver:g selector:@selector(didBecomeActive:) name:UIApplicationDidBecomeActiveNotification object:nil];
    [c addObserver:g selector:@selector(didEnterBackground:) name:UIApplicationDidEnterBackgroundNotification object:nil];
    [[UNUserNotificationCenter currentNotificationCenter]
        requestAuthorizationWithOptions:(UNAuthorizationOptionAlert | UNAuthorizationOptionSound | UNAuthorizationOptionBadge)
        completionHandler:^(BOOL granted, NSError *_Nullable error) { (void)granted; (void)error; }];
}

// Silent local notification (the "you won't receive while closed" warning, pings).
void anarchia_ios_notify(const char *title, const char *body) {
    if (title == NULL || body == NULL) return;
    UNMutableNotificationContent *content = [[UNMutableNotificationContent alloc] init];
    content.title = [NSString stringWithUTF8String:title];
    content.body = [NSString stringWithUTF8String:body];
    content.sound = nil; // silent — no sound, no vibration for this
    UNNotificationRequest *req = [UNNotificationRequest requestWithIdentifier:[[NSUUID UUID] UUIDString]
                                                                      content:content trigger:nil];
    [[UNUserNotificationCenter currentNotificationCenter] addNotificationRequest:req withCompletionHandler:nil];
}

// ================= microphone =================

bool anarchia_ios_mic(bool ask) {
    AVAudioSession *s = [AVAudioSession sharedInstance];
    AVAudioSessionRecordPermission perm = s.recordPermission;
    if (perm == AVAudioSessionRecordPermissionGranted) return true;
    if (perm == AVAudioSessionRecordPermissionUndetermined && ask) {
        [s requestRecordPermission:^(BOOL granted) { (void)granted; }];
    }
    return false;
}

// ================= file / photo / camera picker =================
// Async like Android: `anarchia_ios_pick` presents the UI; the chosen file is copied into the
// sandbox and its path returned by `anarchia_ios_take_picked` (NULL = nothing yet; "" = cancelled).

static NSString *g_pickedPath = nil;    // the last picked file (copied into Documents)
static BOOL g_pickReady = NO;           // an answer is waiting
static id g_pickDelegate = nil;         // kept alive while the picker is up

static void pickDone(NSString *path) {
    @synchronized (AnarchiaGlue.shared) { g_pickedPath = path; g_pickReady = YES; }
    g_pickDelegate = nil;
}
static NSString *copyIntoDocuments(NSURL *src, NSString *suggested) {
    NSString *name = suggested.length ? suggested : (src.lastPathComponent.length ? src.lastPathComponent : @"file");
    NSString *dst = [documentsDir() stringByAppendingPathComponent:[NSString stringWithFormat:@"%@-%@", [[NSUUID UUID] UUIDString], name]];
    [[NSFileManager defaultManager] removeItemAtPath:dst error:nil];
    NSError *err = nil;
    if ([[NSFileManager defaultManager] copyItemAtURL:src toURL:[NSURL fileURLWithPath:dst] error:&err]) return dst;
    return nil;
}

@interface AnarchiaPicker : NSObject <PHPickerViewControllerDelegate, UIDocumentPickerDelegate,
                                      UIImagePickerControllerDelegate, UINavigationControllerDelegate>
@end
@implementation AnarchiaPicker
// Photos (PHPicker).
- (void)picker:(PHPickerViewController *)picker didFinishPicking:(NSArray<PHPickerResult *> *)results API_AVAILABLE(ios(14)) {
    [picker dismissViewControllerAnimated:YES completion:nil];
    if (results.count == 0) { pickDone(@""); return; }
    NSItemProvider *p = results.firstObject.itemProvider;
    NSString *type = (NSString *)UTTypeImage.identifier;
    [p loadFileRepresentationForTypeIdentifier:type completionHandler:^(NSURL *url, NSError *error) {
        NSString *path = (url && !error) ? copyIntoDocuments(url, url.lastPathComponent) : nil;
        dispatch_async(dispatch_get_main_queue(), ^{ pickDone(path ?: @""); });
    }];
}
// Files (UIDocumentPicker).
- (void)documentPicker:(UIDocumentPickerViewController *)controller didPickDocumentsAtURLs:(NSArray<NSURL *> *)urls {
    if (urls.count == 0) { pickDone(@""); return; }
    NSURL *src = urls.firstObject;
    BOOL scoped = [src startAccessingSecurityScopedResource];
    NSString *path = copyIntoDocuments(src, src.lastPathComponent);
    if (scoped) [src stopAccessingSecurityScopedResource];
    pickDone(path ?: @"");
}
- (void)documentPickerWasCancelled:(UIDocumentPickerViewController *)controller { pickDone(@""); }
// Camera (UIImagePickerController).
- (void)imagePickerController:(UIImagePickerController *)picker didFinishPickingMediaWithInfo:(NSDictionary *)info {
    [picker dismissViewControllerAnimated:YES completion:nil];
    UIImage *img = info[UIImagePickerControllerOriginalImage];
    NSData *jpeg = img ? UIImageJPEGRepresentation(img, 0.9) : nil;
    NSString *path = nil;
    if (jpeg) {
        path = [documentsDir() stringByAppendingPathComponent:[NSString stringWithFormat:@"%@-photo.jpg", [[NSUUID UUID] UUIDString]]];
        if (![jpeg writeToFile:path atomically:YES]) path = nil;
    }
    pickDone(path ?: @"");
}
- (void)imagePickerControllerDidCancel:(UIImagePickerController *)picker {
    [picker dismissViewControllerAnimated:YES completion:nil];
    pickDone(@"");
}
@end

// kind: 0 = any file, 1 = image, 2 = camera photo
void anarchia_ios_pick(int32_t kind) {
    @synchronized (AnarchiaGlue.shared) { g_pickReady = NO; g_pickedPath = nil; }
    dispatch_async(dispatch_get_main_queue(), ^{
        AnarchiaPicker *d = [AnarchiaPicker new];
        g_pickDelegate = d;
        UIViewController *top = topVC();
        if (kind == 2) {
            if (![UIImagePickerController isSourceTypeAvailable:UIImagePickerControllerSourceTypeCamera]) { pickDone(@""); return; }
            UIImagePickerController *ip = [UIImagePickerController new];
            ip.sourceType = UIImagePickerControllerSourceTypeCamera;
            ip.delegate = d;
            [top presentViewController:ip animated:YES completion:nil];
        } else if (kind == 1) {
            PHPickerConfiguration *cfg = [[PHPickerConfiguration alloc] init];
            cfg.selectionLimit = 1;
            cfg.filter = [PHPickerFilter imagesFilter];
            PHPickerViewController *pp = [[PHPickerViewController alloc] initWithConfiguration:cfg];
            pp.delegate = d;
            [top presentViewController:pp animated:YES completion:nil];
        } else {
            UIDocumentPickerViewController *dp = [[UIDocumentPickerViewController alloc]
                initForOpeningContentTypes:@[ UTTypeItem ] asCopy:YES];
            dp.delegate = d;
            dp.allowsMultipleSelection = NO;
            [top presentViewController:dp animated:YES completion:nil];
        }
    });
}

char *anarchia_ios_take_picked(void) {
    @synchronized (AnarchiaGlue.shared) {
        if (!g_pickReady) return NULL;
        g_pickReady = NO;
        NSString *p = g_pickedPath ?: @"";
        g_pickedPath = nil;
        return dupstr(p);
    }
}

// ================= save a file the user keeps =================
// Writes into Documents (visible in the Files app when UIFileSharingEnabled is set). Returns the path.

char *anarchia_ios_save(const char *name, const uint8_t *bytes, int32_t len) {
    if (name == NULL || bytes == NULL || len < 0) return NULL;
    NSString *fname = [NSString stringWithUTF8String:name];
    NSString *path = [documentsDir() stringByAppendingPathComponent:fname];
    NSData *data = [NSData dataWithBytes:bytes length:(NSUInteger)len];
    if (![data writeToFile:path atomically:YES]) return NULL;
    return dupstr(path);
}

// ================= web window (WKWebView) =================
// Anarchia's own full-screen web window — cloud sign-in (the redirect to 127.0.0.1 reaches the app's
// local listener) and the media player. Mirrors Android's showWeb/closeWeb/webOpen.

// Forward declaration: closeTapped (below) calls this before its definition.
void anarchia_ios_web_close(void);

@interface AnarchiaWebVC : UIViewController
@property (nonatomic, strong) WKWebView *web;
@end
@implementation AnarchiaWebVC
- (void)viewDidLoad {
    [super viewDidLoad];
    self.view.backgroundColor = UIColor.blackColor;
    WKWebViewConfiguration *cfg = [[WKWebViewConfiguration alloc] init];
    cfg.allowsInlineMediaPlayback = YES;
    cfg.mediaTypesRequiringUserActionForPlayback = WKAudiovisualMediaTypeNone; // the Media feed plays as it's scrolled
    self.web = [[WKWebView alloc] initWithFrame:self.view.bounds configuration:cfg];
    self.web.autoresizingMask = UIViewAutoresizingFlexibleWidth | UIViewAutoresizingFlexibleHeight;
    [self.view addSubview:self.web];
    UIButton *close = [UIButton buttonWithType:UIButtonTypeSystem];
    [close setTitle:@"Close" forState:UIControlStateNormal];
    close.tintColor = UIColor.whiteColor;
    close.frame = CGRectMake(12, 44, 80, 36);
    [close addTarget:self action:@selector(closeTapped) forControlEvents:UIControlEventTouchUpInside];
    [self.view addSubview:close];
}
- (void)closeTapped { anarchia_ios_web_close(); }
@end

static AnarchiaWebVC *g_webVC = nil;

void anarchia_ios_web_open(const char *url) {
    if (url == NULL) return;
    NSString *u = [NSString stringWithUTF8String:url];
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_webVC == nil) {
            g_webVC = [AnarchiaWebVC new];
            g_webVC.modalPresentationStyle = UIModalPresentationFullScreen;
        }
        NSURL *nsurl = [NSURL URLWithString:u];
        if (nsurl) [g_webVC.web loadRequest:[NSURLRequest requestWithURL:nsurl]];
        UIViewController *top = topVC();
        if (g_webVC.presentingViewController == nil) [top presentViewController:g_webVC animated:YES completion:nil];
    });
}
void anarchia_ios_web_close(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_webVC) { [g_webVC dismissViewControllerAnimated:YES completion:nil]; g_webVC = nil; }
    });
}
bool anarchia_ios_web_is_open(void) { return g_webVC != nil; }

// ================= camera for calls (AVCaptureSession) =================
// Hands JPEG frames to Rust, exactly like Android's CamCapture. media.rs polls `cam_take`.

@interface AnarchiaCam : NSObject <AVCaptureVideoDataOutputSampleBufferDelegate>
@property (nonatomic, strong) AVCaptureSession *session;
@property (nonatomic, strong) dispatch_queue_t queue;
@property (nonatomic, strong) NSData *latest;   // newest frame as JPEG
@property (nonatomic, strong) NSString *error;
@property (nonatomic, strong) CIContext *ci;
@end

static AnarchiaCam *g_cam = nil;

@implementation AnarchiaCam
- (void)captureOutput:(AVCaptureOutput *)output didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer fromConnection:(AVCaptureConnection *)connection {
    CVImageBufferRef pix = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pix) return;
    CIImage *ci = [CIImage imageWithCVPixelBuffer:pix];
    CGImageRef cg = [self.ci createCGImage:ci fromRect:ci.extent];
    if (!cg) return;
    UIImage *img = [UIImage imageWithCGImage:cg];
    CGImageRelease(cg);
    NSData *jpeg = UIImageJPEGRepresentation(img, 0.6);
    @synchronized (self) { self.latest = jpeg; }
}
@end

char *anarchia_ios_cam_list(void) {
    NSMutableArray<NSString *> *out = [NSMutableArray array];
    if ([AVCaptureDevice defaultDeviceWithDeviceType:AVCaptureDeviceTypeBuiltInWideAngleCamera mediaType:AVMediaTypeVideo position:AVCaptureDevicePositionFront])
        [out addObject:@"front|Front camera"];
    if ([AVCaptureDevice defaultDeviceWithDeviceType:AVCaptureDeviceTypeBuiltInWideAngleCamera mediaType:AVMediaTypeVideo position:AVCaptureDevicePositionBack])
        [out addObject:@"back|Back camera"];
    return dupstr([out componentsJoinedByString:@"\n"]);
}

// Returns "0" (frames arrive already upright) or "permission" / "error: ...".
char *anarchia_ios_cam_start(const char *id) {
    AVAuthorizationStatus st = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
    if (st == AVAuthorizationStatusNotDetermined) {
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL granted) { (void)granted; }];
        return dupstr(@"permission");
    }
    if (st != AVAuthorizationStatusAuthorized) return dupstr(@"permission");

    NSString *which = id ? [NSString stringWithUTF8String:id] : @"front";
    AVCaptureDevicePosition pos = [which isEqualToString:@"back"] ? AVCaptureDevicePositionBack : AVCaptureDevicePositionFront;
    AVCaptureDevice *dev = [AVCaptureDevice defaultDeviceWithDeviceType:AVCaptureDeviceTypeBuiltInWideAngleCamera mediaType:AVMediaTypeVideo position:pos];
    if (!dev) return dupstr(@"error: no camera");

    NSError *err = nil;
    AVCaptureDeviceInput *in = [AVCaptureDeviceInput deviceInputWithDevice:dev error:&err];
    if (!in || err) return dupstr([NSString stringWithFormat:@"error: %@", err.localizedDescription ?: @"camera input"]);

    AnarchiaCam *cam = [AnarchiaCam new];
    cam.ci = [CIContext contextWithOptions:nil];
    cam.queue = dispatch_queue_create("org.anarchia.cam", DISPATCH_QUEUE_SERIAL);
    cam.session = [[AVCaptureSession alloc] init];
    cam.session.sessionPreset = AVCaptureSessionPresetMedium;
    if ([cam.session canAddInput:in]) [cam.session addInput:in];
    AVCaptureVideoDataOutput *out = [[AVCaptureVideoDataOutput alloc] init];
    // ARC requires a __bridge cast from the CoreFoundation CFStringRef key to an ObjC object.
    out.videoSettings = @{ (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_32BGRA) };
    out.alwaysDiscardsLateVideoFrames = YES;
    [out setSampleBufferDelegate:cam queue:cam.queue];
    if ([cam.session canAddOutput:out]) [cam.session addOutput:out];
    AVCaptureConnection *conn = [out connectionWithMediaType:AVMediaTypeVideo];
    if (conn.isVideoOrientationSupported) conn.videoOrientation = AVCaptureVideoOrientationPortrait;
    if (pos == AVCaptureDevicePositionFront && conn.isVideoMirroringSupported) conn.videoMirrored = YES;
    [cam.session startRunning];
    g_cam = cam;
    return dupstr(@"0");
}

uint8_t *anarchia_ios_cam_take(int32_t *out_len) {
    AnarchiaCam *cam = g_cam;
    if (!cam) { if (out_len) *out_len = 0; return NULL; }
    NSData *d = nil;
    @synchronized (cam) { d = cam.latest; cam.latest = nil; }
    if (!d || d.length == 0) { if (out_len) *out_len = 0; return NULL; }
    uint8_t *buf = malloc(d.length);
    if (!buf) { if (out_len) *out_len = 0; return NULL; }
    memcpy(buf, d.bytes, d.length);
    if (out_len) *out_len = (int32_t)d.length;
    return buf;
}

char *anarchia_ios_cam_error(void) {
    AnarchiaCam *cam = g_cam;
    return dupstr(cam.error ?: @"");
}

void anarchia_ios_cam_stop(void) {
    AnarchiaCam *cam = g_cam;
    g_cam = nil;
    if (cam) { [cam.session stopRunning]; }
}
