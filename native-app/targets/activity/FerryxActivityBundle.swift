import ActivityKit
import SwiftUI
import WidgetKit

// Stub: a live activity nothing starts. Todo 20 replaces it and its attributes.
struct FerryxStubAttributes: ActivityAttributes {
    struct ContentState: Codable, Hashable {
        var title: String
    }
}

struct FerryxStubActivity: Widget {
    var body: some WidgetConfiguration {
        ActivityConfiguration(for: FerryxStubAttributes.self) { context in
            Text(context.state.title)
        } dynamicIsland: { context in
            DynamicIsland {
                DynamicIslandExpandedRegion(.center) { Text(context.state.title) }
            } compactLeading: {
                Text("F")
            } compactTrailing: {
                EmptyView()
            } minimal: {
                Text("F")
            }
        }
    }
}

@main
struct FerryxActivityBundle: WidgetBundle {
    var body: some Widget {
        FerryxStubActivity()
    }
}
