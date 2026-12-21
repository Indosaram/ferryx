import Foundation

#if canImport(ActivityKit)
import ActivityKit

/// ActivityKit attributes for an active Ferryx agent session Live Activity / Dynamic Island.
public struct AgentActivityAttributes: ActivityAttributes {
    public struct ContentState: Codable, Hashable {
        public var state: String
        public var title: String
        public var subtitle: String
        public var progress: Double?
        public var updatedAt: Date
        public var decisionId: String?
        public var canRespond: Bool

        public init(
            state: String,
            title: String,
            subtitle: String,
            progress: Double? = nil,
            updatedAt: Date = Date(),
            decisionId: String? = nil,
            canRespond: Bool = false
        ) {
            self.state = state
            self.title = title
            self.subtitle = subtitle
            self.progress = progress
            self.updatedAt = updatedAt
            self.decisionId = decisionId
            self.canRespond = canRespond
        }
    }

    public var sessionId: String
    public var agentName: String

    public init(sessionId: String, agentName: String) {
        self.sessionId = sessionId
        self.agentName = agentName
    }
}
#endif

#if canImport(SwiftUI) && canImport(WidgetKit) && canImport(ActivityKit)
import SwiftUI
import WidgetKit

@available(iOS 16.2, *)
public struct AgentActivityWidget: Widget {
    public init() {}

    public var body: some WidgetConfiguration {
        ActivityConfiguration(for: AgentActivityAttributes.self) { context in
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(context.attributes.agentName)
                        .font(.caption.weight(.semibold))
                    Spacer()
                    Text(context.state.state.capitalized)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                Text(context.state.title)
                    .font(.headline)
                if !context.state.subtitle.isEmpty {
                    Text(context.state.subtitle)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
                if let progress = context.state.progress {
                    ProgressView(value: min(max(progress, 0), 1))
                }
            }
            .padding()
        } dynamicIsland: { context in
            DynamicIsland {
                DynamicIslandExpandedRegion(.leading) {
                    Text(context.attributes.agentName)
                        .font(.caption.weight(.semibold))
                }
                DynamicIslandExpandedRegion(.trailing) {
                    Text(context.state.state.capitalized)
                        .font(.caption2)
                }
                DynamicIslandExpandedRegion(.bottom) {
                    Text(context.state.title)
                        .font(.subheadline)
                }
            } compactLeading: {
                Image(systemName: context.state.canRespond ? "exclamationmark.circle.fill" : "bolt.fill")
            } compactTrailing: {
                if let progress = context.state.progress {
                    Text("\(Int(min(max(progress, 0), 1) * 100))%")
                        .font(.caption2.monospacedDigit())
                } else {
                    Text(context.state.state.prefix(1).uppercased())
                        .font(.caption2.weight(.bold))
                }
            } minimal: {
                Image(systemName: context.state.canRespond ? "exclamationmark.circle.fill" : "bolt.fill")
            }
        }
    }
}
#endif
