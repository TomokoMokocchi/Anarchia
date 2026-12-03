// iOS entry point. Installs the lifecycle/notification glue, then hands control to Rust
// (anarchia_ios_main runs winit's UIApplicationMain and never returns).
#import <UIKit/UIKit.h>

extern void anarchia_glue_install(void);
extern void anarchia_ios_main(void);

int main(int argc, char *argv[]) {
    @autoreleasepool {
        anarchia_glue_install();
        anarchia_ios_main();
        return 0;
    }
}
