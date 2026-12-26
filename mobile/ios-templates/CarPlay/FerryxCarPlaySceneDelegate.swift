import CarPlay
import UIKit

/// The CarPlay scene for Ferryx.
///
/// iOS instantiates this class because `Info.plist` declares it under
/// `CPTemplateApplicationSceneSessionRoleApplication` (written by
/// `mobile/scripts/ios-patches.mjs`). Without Apple's
/// `com.apple.developer.carplay-voice-based-conversation` grant the system never creates the
/// scene, so the class sitting in the bundle is inert rather than harmful.
///
/// The class name must stay in sync with `CARPLAY_SCENE_CLASS` in `ios-patches.mjs`: the plist
/// names it as `$(PRODUCT_MODULE_NAME).FerryxCarPlaySceneDelegate`, so it is a plain Swift class
/// with no `@objc(Name)` override.
final class FerryxCarPlaySceneDelegate: UIResponder, CPTemplateApplicationSceneDelegate {
    private var conversation: CarPlayConversation?

    func templateApplicationScene(
        _ scene: CPTemplateApplicationScene,
        didConnect interfaceController: CPInterfaceController
    ) {
        let conversation = CarPlayConversation(
            interfaceController: interfaceController,
            voice: SystemCarPlayVoice(),
            transport: RustCarPlayTransport()
        )
        self.conversation = conversation
        conversation.start()
    }

    func templateApplicationScene(
        _ scene: CPTemplateApplicationScene,
        didDisconnectInterfaceController interfaceController: CPInterfaceController
    ) {
        conversation?.stop()
        conversation = nil
    }
}
