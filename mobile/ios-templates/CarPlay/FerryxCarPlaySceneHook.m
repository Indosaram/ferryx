// tao 0.37.1 answers every scene-configuration request itself and overwrites the delegate class
// with its own `TaoSceneDelegate` (`configuration_for_connecting_scene_session` in
// `platform_impl/ios/view.rs`). That silently replaces the CarPlay delegate declared in
// Info.plist, so the car scene would connect to a delegate that knows nothing about CarPlay.
//
// This file re-answers that one request for the CarPlay role and lets every other role fall
// through to tao. It trusts the Info.plist configuration rather than naming a Swift class here,
// so a product rename cannot break it: UIKit already parsed `UISceneDelegateClassName`.
#import <CarPlay/CarPlay.h>
#import <UIKit/UIKit.h>
#import <objc/runtime.h>

static IMP FerryxOriginalConfigurationForConnecting;

// Signature of `-[UIApplicationDelegate application:configurationForConnectingSceneSession:options:]`.
typedef id (*FerryxSceneConfigurationFn)(id, SEL, UIApplication *, UISceneSession *, UISceneConnectionOptions *);

static id FerryxConfigurationForConnecting(id self, SEL _cmd, UIApplication *application,
                                           UISceneSession *session, UISceneConnectionOptions *options) {
  if ([session.role isEqualToString:CPTemplateApplicationSceneSessionRoleApplication]) {
    // UIKit fills `session.configuration` from the Info.plist entry for the role before asking.
    // A configuration built with a nil name matches no `UISceneConfigurationName`, so it carries
    // no delegate class and the request used to fall through to tao's `TaoSceneDelegate`.
    UISceneConfiguration *configuration = session.configuration;
    // Non-nil only when the Info.plist declares a CarPlay scene; otherwise tao keeps the role.
    if (configuration.delegateClass != Nil) return configuration;
  }
  return ((FerryxSceneConfigurationFn)FerryxOriginalConfigurationForConnecting)(self, _cmd, application,
                                                                              session, options);
}

static void FerryxInstallSceneHook(void) {
  if (FerryxOriginalConfigurationForConnecting != NULL) return;
  Class appDelegate = NSClassFromString(@"AppDelegate");
  SEL selector = @selector(application:configurationForConnectingSceneSession:options:);
  Method method = appDelegate == Nil ? NULL : class_getInstanceMethod(appDelegate, selector);
  if (method == NULL) return;
  FerryxOriginalConfigurationForConnecting =
      method_setImplementation(method, (IMP)FerryxConfigurationForConnecting);
}

// tao registers its `AppDelegate` class while starting the app, after images load, so the hook is
// installed on the launch notification instead of at load time. CarPlay can launch the app on the
// car screen alone, and UIKit asks for that scene's configuration right after launch finishes, so
// the observer runs synchronously on the posting thread (nil queue): a block queued for a later
// turn of the main loop could miss that first request.
__attribute__((constructor)) static void FerryxCarPlaySceneHookInstall(void) {
  [[NSNotificationCenter defaultCenter] addObserverForName:UIApplicationDidFinishLaunchingNotification
                                                    object:nil
                                                     queue:nil
                                                 usingBlock:^(__unused NSNotification *note) {
                                                   FerryxInstallSceneHook();
                                                 }];
}
