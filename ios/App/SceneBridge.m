// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

// UIKit requires the scene life cycle for apps built with the iOS 27 SDK and
// stops an app that does not adopt it. winit 0.30, which eframe runs on,
// creates its window the older way: with a frame and no scene. This bridge
// adopts the scene life cycle for it. Every window created before the scene
// connects is remembered and attached once it does; any window created later
// is attached at once. Nothing else of UIKit is touched.

#import <UIKit/UIKit.h>
#import <objc/runtime.h>

static __weak UIWindowScene *connectedScene;
static NSHashTable<UIWindow *> *pendingWindows;

@interface DevserialSceneDelegate : UIResponder <UIWindowSceneDelegate>
@end

@implementation DevserialSceneDelegate

- (void)scene:(UIScene *)scene
    willConnectToSession:(UISceneSession *)session
                 options:(UISceneConnectionOptions *)connectionOptions {
    (void)session;
    (void)connectionOptions;
    if (![scene isKindOfClass:[UIWindowScene class]]) {
        return;
    }
    connectedScene = (UIWindowScene *)scene;
    for (UIWindow *window in pendingWindows.allObjects) {
        window.windowScene = connectedScene;
        [window makeKeyAndVisible];
    }
    [pendingWindows removeAllObjects];
}

@end

@implementation UIWindow (DevserialScene)

+ (void)load {
    pendingWindows = [NSHashTable weakObjectsHashTable];
    Method original = class_getInstanceMethod(self, @selector(initWithFrame:));
    Method adopting = class_getInstanceMethod(self, @selector(devserial_initWithFrame:));
    method_exchangeImplementations(original, adopting);
}

- (instancetype)devserial_initWithFrame:(CGRect)frame {
    // The implementations are exchanged: this calls UIKit's initWithFrame:.
    UIWindow *window = [self devserial_initWithFrame:frame];
    if (window == nil || window.windowScene != nil) {
        return window;
    }
    UIWindowScene *scene = connectedScene;
    if (scene != nil) {
        window.windowScene = scene;
    } else {
        [pendingWindows addObject:window];
    }
    return window;
}

@end
