// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

// UIKit requires the scene life cycle for apps built with the iOS 27 SDK and
// stops an app that does not adopt it. winit 0.30, which eframe runs on,
// creates its window the older way: with a frame and no scene. This bridge
// adopts the scene life cycle for it. Every window created before the scene
// connects is remembered and attached once it does; any window created later
// is attached at once. It also tells the Rust side how far the on-screen
// keyboard covers the window, which winit does not report.

#import <UIKit/UIKit.h>
#import <objc/runtime.h>

extern void devserial_ios_keyboard_inset(double points);
extern void devserial_ios_interface_orientation(long orientation);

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
    devserial_ios_interface_orientation((long)connectedScene.effectiveGeometry.interfaceOrientation);
    [[NSNotificationCenter defaultCenter]
        addObserverForName:UIKeyboardWillChangeFrameNotification
                    object:nil
                     queue:[NSOperationQueue mainQueue]
                usingBlock:^(NSNotification *note) {
                    UIWindow *window = connectedScene.keyWindow;
                    if (window == nil) {
                        return;
                    }
                    CGRect end = [note.userInfo[UIKeyboardFrameEndUserInfoKey] CGRectValue];
                    CGRect inWindow = [window convertRect:end fromCoordinateSpace:window.screen.coordinateSpace];
                    CGFloat covered = CGRectGetMaxY(window.bounds) - CGRectGetMinY(inWindow);
                    if (CGRectGetMinY(inWindow) >= CGRectGetMaxY(window.bounds)) {
                        covered = 0;
                    }
                    devserial_ios_keyboard_inset(covered > 0 ? covered : 0);
                }];
    [[NSNotificationCenter defaultCenter]
        addObserverForName:UIKeyboardWillHideNotification
                    object:nil
                     queue:[NSOperationQueue mainQueue]
                usingBlock:^(NSNotification *note) {
                    (void)note;
                    devserial_ios_keyboard_inset(0);
                }];
    for (UIWindow *window in pendingWindows.allObjects) {
        window.windowScene = connectedScene;
        [window makeKeyAndVisible];
    }
    [pendingWindows removeAllObjects];
}

- (void)windowScene:(UIWindowScene *)windowScene
    didUpdateCoordinateSpace:(id<UICoordinateSpace>)previousCoordinateSpace
        interfaceOrientation:(UIInterfaceOrientation)previousInterfaceOrientation
             traitCollection:(UITraitCollection *)previousTraitCollection {
    (void)previousCoordinateSpace;
    (void)previousInterfaceOrientation;
    (void)previousTraitCollection;
    devserial_ios_interface_orientation((long)windowScene.effectiveGeometry.interfaceOrientation);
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
