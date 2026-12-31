import UserNotifications

// Stub: delivers every notification unchanged. Todo 10 replaces it with decryption.
final class NotificationService: UNNotificationServiceExtension {
    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        let group = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: "group.com.ferryx.mobile")
        NSLog("ferryx-app-group notify available=%d", group != nil ? 1 : 0)
        contentHandler(request.content)
    }
}
