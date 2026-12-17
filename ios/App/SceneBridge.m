// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

// UIKit requires the scene life cycle for apps built with the iOS 27 SDK and
// stops an app that does not adopt it. winit 0.30, which eframe runs on,
// creates its window the older way: with a frame and no scene. This bridge
// adopts the scene life cycle for it. Every window created before the scene
// connects is remembered and attached once it does; any window created later
// is attached at once. It also tells the Rust side how far the on-screen
// keyboard covers the window, which winit does not report, and gives the
// window's view controller the key commands that iPadOS lists while Cmd is
// held on a hardware keyboard.

#import <UIKit/UIKit.h>
#import <objc/runtime.h>

extern void devserial_ios_keyboard_inset(double points);
extern void devserial_ios_interface_orientation(long orientation);

static __weak UIWindowScene *connectedScene;

// Set by a key command, taken once by the Rust side (`platform.rs`).
static BOOL focusFilterRequested = NO;
static BOOL focusInputRequested = NO;
static BOOL sendHistoryRequested = NO;
static char keyCommandsInstalled;

static BOOL take(BOOL *flag) {
    BOOL was = *flag;
    *flag = NO;
    return was;
}

BOOL devserial_ios_take_focus_filter(void) { return take(&focusFilterRequested); }
BOOL devserial_ios_take_focus_input(void) { return take(&focusInputRequested); }
BOOL devserial_ios_take_send_history(void) { return take(&sendHistoryRequested); }

// The action of the key commands, added to winit's view controller class.
static void devserialKeyCommand(id self, SEL _cmd, UIKeyCommand *command) {
    (void)_cmd;
    NSString *input = command.input;
    if ([input isEqualToString:@"f"]) {
        focusFilterRequested = YES;
    } else if ([input isEqualToString:@"l"]) {
        focusInputRequested = YES;
    } else if ([input isEqualToString:@"y"]) {
        sendHistoryRequested = YES;
    }
    // The command took the key, so winit sees no event: ask for a frame, in
    // which the Rust side takes the request.
    [((UIViewController *)self).view setNeedsDisplay];
}

// Cmd+F, Cmd+L and Cmd+Y as key commands of the window's view controller,
// once: as on the Mac, where they are menu items. The Rust side handles the
// same keys itself on systems without them.
static void installKeyCommands(UIWindow *window) {
    UIViewController *controller = window.rootViewController;
    if (controller == nil || objc_getAssociatedObject(controller, &keyCommandsInstalled) != nil) {
        return;
    }
    objc_setAssociatedObject(controller, &keyCommandsInstalled, @YES, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    SEL action = NSSelectorFromString(@"devserialKeyCommand:");
    class_addMethod([controller class], action, (IMP)devserialKeyCommand, "v@:@");
    NSArray<NSArray<NSString *> *> *commands = @[
        @[ @"f", @"Filter Output" ],
        @[ @"l", @"Send Field" ],
        @[ @"y", @"Send History" ],
    ];
    for (NSArray<NSString *> *command in commands) {
        [controller addKeyCommand:[UIKeyCommand commandWithTitle:command[1]
                                                           image:nil
                                                          action:action
                                                           input:command[0]
                                                   modifierFlags:UIKeyModifierCommand
                                                    propertyList:nil]];
    }
}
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
    // winit sets the view controller after it creates the window, so the key
    // commands are added once the window is shown.
    [[NSNotificationCenter defaultCenter]
        addObserverForName:UIWindowDidBecomeKeyNotification
                    object:nil
                     queue:[NSOperationQueue mainQueue]
                usingBlock:^(NSNotification *note) {
                    installKeyCommands((UIWindow *)note.object);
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
