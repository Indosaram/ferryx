#import <Foundation/Foundation.h>

// In the Rust core, which the app links statically (crates/ferryx-mobile-ffi/src/push/ios.rs). It
// keeps the token for the mail relay and syncs mail on a signal.
void ferryx_push_store_token(const char *_Nullable token, bool sandbox);
/// False: no relay signal, and `completion` was not called.
bool ferryx_push_handle_signal(const char *_Nullable userInfo, void (^_Nonnull completion)(NSUInteger result));
