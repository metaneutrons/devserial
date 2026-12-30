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
// held on a hardware keyboard. Last, it hands the Return key of the on-screen
// keyboard, and of a hardware one, to the Rust side, which would otherwise
// never see it.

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

// Return presses of the on-screen keyboard not yet taken by the Rust side.
static unsigned int pendingReturns = 0;
static IMP originalInsertText;
static char insertTextWrapped;

unsigned int devserial_ios_take_returns(void) {
    unsigned int count = pendingReturns;
    pendingReturns = 0;
    return count;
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
// The on-screen keyboard sends Return as the text "\n". winit passes it on
// as a typed character, and egui drops it as a control character, so a
// single-line field never sees Enter and Send by Return does nothing. This
// takes every line break out of the text, passes the rest on to winit and
// counts the breaks for the Rust side, which turns them into Enter presses
// (`platform.rs`). winit 0.30 reads no key presses on iOS, so the Return of
// a hardware keyboard on an iPad arrives the same way and is handled too.
static void devserialInsertText(id self, SEL _cmd, NSString *text) {
    NSArray<NSString *> *parts =
        [text componentsSeparatedByCharactersInSet:[NSCharacterSet newlineCharacterSet]];
    void (*insert)(id, SEL, NSString *) = (void (*)(id, SEL, NSString *))originalInsertText;
    for (NSUInteger i = 0; i < parts.count; i++) {
        if (parts[i].length > 0) {
            insert(self, _cmd, parts[i]);
        }
        if (i + 1 < parts.count) {
            pendingReturns += 1;
        }
    }
    if (parts.count > 1) {
        // Nothing reached winit for the break, so ask for a frame in which
        // the Rust side takes it.
        [(UIView *)self setNeedsDisplay];
    }
}

// Wrap insertText: of winit's view class, once. The class is only known once
// winit has made its view.
static void wrapInsertText(UIWindow *window) {
    UIView *view = window.rootViewController.view;
    if (view == nil || insertTextWrapped) {
        return;
    }
    SEL selector = @selector(insertText:);
    Method method = class_getInstanceMethod([view class], selector);
    if (method == NULL) {
        return;
    }
    insertTextWrapped = 1;
    originalInsertText = method_setImplementation(method, (IMP)devserialInsertText);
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
                    wrapInsertText((UIWindow *)note.object);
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
