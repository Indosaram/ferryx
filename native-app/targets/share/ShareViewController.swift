import UIKit

// Stub: closes the share sheet without taking anything. Todo 20 replaces it.
final class ShareViewController: UIViewController {
    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        let group = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: "group.com.ferryx.mobile")
        NSLog("ferryx-app-group share available=%d", group != nil ? 1 : 0)
        extensionContext?.cancelRequest(withError: CocoaError(.userCancelled))
    }
}
