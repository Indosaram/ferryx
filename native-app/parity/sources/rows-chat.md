# Chat / supervisor / voice parity rows
RA = ui/src/remote/RemoteApp.tsx. "Phone" = !desktopSidebar (RA:2392). Platform "both" = iOS + Android shell. Test column: sibling test file that targets the component; per-behavior assertion not audited.

## Chat: transcript
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| CH-001 | Chat | Opening chat shows the transcript of the selected session | ui/src/remote/RemoteApp.tsx:11386 | GET /api/v1/reference-chat/{sid} + WS /api/v1/events | connecting, loading, live | both | RemoteApp.referenceChat.test.tsx | reachable (RA:11386 chat view mount) |
| CH-002 | Chat | While host connects, a Connecting body is shown instead of transcript | ui/src/remote/RemoteApp.tsx:11337 | connection state | connecting | both | none found | reachable (RA:11386 chat view mount) |
| CH-003 | Chat | While history loads, a loading state is shown | ui/src/remote/RemoteApp.tsx:11561 | reference-chat history | loading | both | none found | reachable (RA:11386 chat view mount) |
| CH-004 | Chat | Lists over 40 rows are virtualized; scrolling shows the right messages without blank gaps | ui/src/remote/chat/MobileChatWorkspace.tsx:781 | local UI | long history | both | MobileChatWorkspace.virtualization.test.tsx | reachable (RA:11386 chat view mount) |
| CH-005 | Chat | While pinned at bottom, new output auto-scrolls into view; scrolling up stops following | ui/src/remote/chat/MobileChatWorkspace.tsx:832 | WS events | following, detached | both | MobileChatWorkspace.test.tsx | reachable (RA:11386 chat view mount) |
| CH-006 | Chat | Sending a message jumps to bottom and resumes following | ui/src/remote/chat/MobileChatWorkspace.tsx:969 | local UI | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-007 | Chat | Prepending older history keeps the reading position anchored | ui/src/remote/chat/MobileChatWorkspace.tsx:941 | local UI | paging | both | none found | reachable (RA:11386 chat view mount) |
| CH-008 | Chat | Hardware Page keys scroll the transcript | ui/src/remote/chat/MobileChatWorkspace.tsx:1006 | local UI | keyboard only | both | none found | reachable (RA:11386 chat view mount) |
| CH-009 | Chat | A scroll-to-end pill appears when away from bottom; tapping it goes to latest | ui/src/remote/chat/MobileChatWorkspace.tsx:1603 | local UI | detached | both | none found | reachable (RA:11386 chat view mount) |
| CH-010 | Chat | Revisiting a thread shows a New messages divider at the last-seen point | ui/src/remote/chat/MobileChatWorkspace.tsx:1489 | local visit watermark | unread | both | ThreadVisitWatermark (none specific) | reachable (RA:11386 chat view mount) |
| CH-011 | Chat | Unanswered activity since the last prompt is surfaced | ui/src/remote/chat/MobileChatWorkspace.tsx:1569 | transcript | unanswered | both | none found | reachable (RA:11386 chat view mount) |
| CH-012 | Chat | Older-messages control loads the previous page of 200 and prepends it | ui/src/remote/RemoteApp.tsx:7417 | GET reference-chat history cursor (limit RA:1727) | loading, error, more | both | RemoteApp.referenceChat.test.tsx | reachable (RA:11386 chat view mount) |
| CH-013 | Chat | When nothing older exists, "Beginning of conversation" is shown | ui/src/remote/chat/MobileChatComponents.tsx:1621 | history cursor | end | both | none found | reachable (RA:11386 chat view mount) |
| CH-014 | Chat | History notice (gap/unavailable history) is shown above the transcript | ui/src/remote/RemoteApp.tsx:8430 | history response | notice | both | none found | reachable (RA:11386 chat view mount) |
| CH-015 | Chat | Legacy (non-reference) sessions show transcript from agent history | ui/src/lib/agentConversation.ts:593 | GET /api/v1/agent-history/{sid} | loaded, error | both | none found | reachable (RA:11386 chat view mount) |
| CH-016 | Chat | Empty conversation shows a hero with starter prompts; tapping one fills/sends it | ui/src/remote/chat/MobileChatWorkspace.tsx:1402 | local UI | empty | both | MobileChatWorkspace.test.tsx | reachable (RA:11386 chat view mount) |
| CH-017 | Chat | Disclosure banner is shown when the host marks the transcript with a disclosure | ui/src/remote/chat/MobileChatWorkspace.tsx:1379 | transcript | present | both | none found | reachable (RA:11386 chat view mount) |
| CH-018 | Chat | An abandoned-session notice is shown | ui/src/remote/chat/MobileChatWorkspace.tsx:1382 | transcript | abandoned | both | none found | reachable (RA:11386 chat view mount) |
| CH-019 | Chat | Host warnings are displayed (CHAT_* warning strings) | ui/src/remote/chat/MobileChatWorkspace.tsx:1370 | RA:1665 warnings | warning | both | none found | reachable (RA:11386 chat view mount) |
| CH-020 | Chat | User message renders as a bubble with its attachments | ui/src/remote/chat/MobileChatMessage.tsx:453 | transcript text part | sent | both | MobileChatMessage.reference.test.tsx | reachable (RA:11386 chat view mount) |
| CH-021 | Chat | An optimistic user message shows a sending indicator until confirmed | ui/src/remote/chat/MobileChatMessage.tsx:481 | local pending | sending | both | none found | reachable (RA:11386 chat view mount) |
| CH-022 | Chat | Assistant text part renders as markdown prose | ui/src/remote/chat/MobileChatComponents.tsx:804 | part kind text | - | both | messages.test.tsx | reachable (RA:11386 chat view mount) |
| CH-023 | Chat | Streaming text grows in place with a streaming cursor | ui/src/remote/chat/MobileChatMessage.tsx:638 | WS delta via referenceHistorySync | streaming | both | partKinds.test.tsx | reachable (RA:11386 chat view mount) |
| CH-024 | Chat | Activity indicator shows thinking / running tool / waiting for input (700ms delayed loader) | ui/src/remote/chat/MobileChatComponents.tsx:81 | session activity | thinking, running_tool, waiting | both | none found | reachable (RA:11386 chat view mount) |
| CH-025 | Chat | Running turn shows elapsed live stopwatch / worked duration | ui/src/remote/chat/MobileChatMessage.tsx:133 | timestamps | running, done | both | useLiveStopwatch.test.ts | reachable (RA:11386 chat view mount) |
| CH-026 | Chat | Runtime turn record renders turn info | ui/src/remote/chat/MobileChatMessage.tsx:420 | transcript | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-027 | Chat | System record renders as a system line | ui/src/remote/chat/MobileChatMessage.tsx:524 | transcript | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-028 | Chat | Custom record types render their custom block | ui/src/remote/chat/MobileChatMessage.tsx:441 | transcript | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-029 | Chat | Thinking part renders as a collapsible thinking block | ui/src/remote/chat/MobileChatComponents.tsx:414 | part thinking | collapsed, expanded | both | partKinds.test.tsx | reachable (RA:11386 chat view mount) |
| CH-030 | Chat | Skill part and turn skills show skill evidence chips | ui/src/remote/chat/MobileChatComponents.tsx:964 | part skill, :1352 | - | both | partKinds.test.tsx | reachable (RA:11386 chat view mount) |
| CH-031 | Chat | Compaction record shows a compaction marker | ui/src/remote/chat/MobileChatComponents.tsx:860 | part compact | - | both | partKinds.test.tsx | reachable (RA:11386 chat view mount) |
| CH-032 | Chat | Notice record shows notice; agent failure retries collapse with Details expander | ui/src/remote/chat/MobileChatComponents.tsx:924 | part notice | failure, retried | both | agentFailure.test.tsx | reachable (RA:11386 chat view mount) |
| CH-033 | Chat | Task-result record shows a result row and expandable block | ui/src/remote/chat/MobileChatComponents.tsx:998 | part taskResult | ok, failed | both | partKinds.test.tsx | reachable (RA:11386 chat view mount) |
| CH-034 | Chat | Image part shows inline thumbnail fetched from host | ui/src/remote/chat/MobileChatComponents.tsx:1092 | GET reference-chat/{sid}/image?ref&thumbnail (RA:8372) | loading, unresolved (1112) | both | useReferenceImageCache.test.tsx | reachable (RA:11386 chat view mount) |
| CH-035 | Chat | Tool call card shows tool name and Running / Failed status | ui/src/remote/chat/MobileChatComponents.tsx:1130 | part tool | running, failed, done | both | toolCallDetail.test.tsx | reachable (RA:11386 chat view mount) |
| CH-036 | Chat | Expanding a tool card shows its input | ui/src/remote/chat/MobileChatComponents.tsx:1197 | part tool | - | both | toolCallDetail.test.tsx | reachable (RA:11386 chat view mount) |
| CH-037 | Chat | Expanding shows its output | ui/src/remote/chat/MobileChatComponents.tsx:1206 | part tool | - | both | toolCallDetail.test.tsx | reachable (RA:11386 chat view mount) |
| CH-038 | Chat | Truncated or expired payload is labelled as such | ui/src/remote/chat/MobileChatComponents.tsx:1217 | payload flags | truncated, expired | both | toolCallDetail.test.tsx | reachable (RA:11386 chat view mount) |
| CH-039 | Chat | Command tool shows exit code | ui/src/remote/chat/MobileChatComponents.tsx:1229 | local UI | - | both | toolCallDetail.test.tsx | reachable (RA:11386 chat view mount) |
| CH-040 | Chat | Whole output can be revealed | ui/src/remote/chat/MobileChatComponents.tsx:1238 | local UI | - | both | toolCallDetail.test.tsx | reachable (RA:11386 chat view mount) |
| CH-041 | Chat | Load details lazily fetches the tool payload | ui/src/remote/chat/MobileChatComponents.tsx:1254 | RA:8406 lazy payload | loading, error | both | toolCallDetail.test.tsx | reachable (RA:11386 chat view mount) |
| CH-042 | Chat | Images returned by tools are shown under the card | ui/src/remote/chat/MobileChatComponents.tsx:1313 | image route | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-043 | Chat | Legacy tool cards and thinking render for older transcripts | ui/src/remote/chat/MobileChatMessage.tsx:587 | legacy history | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-044 | Chat | Consecutive work is grouped with a summary label and status badge | ui/src/remote/chat/referenceWorkGroup.tsx:201 | parts | running, failed | both | referenceWorkGroup.test.tsx | reachable (RA:11386 chat view mount) |
| CH-045 | Chat | Toggling a work group expands/collapses its steps | ui/src/remote/chat/referenceWorkGroup.tsx:359 | local UI | open, closed | both | referenceWorkGroup.test.tsx | reachable (RA:11386 chat view mount) |
| CH-046 | Chat | Turn usage (tokens) is shown for a finished turn | ui/src/remote/chat/referenceWorkGroup.tsx:347 | usage | - | both | referenceWorkGroup.test.tsx | reachable (RA:11386 chat view mount) |
| CH-047 | Chat | "Worked for …" toggle hides/shows intermediate work of a finished turn | ui/src/remote/chat/MobileChatMessage.tsx:565 | local UI | collapsed | both | none found | reachable (RA:11386 chat view mount) |
| CH-048 | Chat | Tool-call visibility preference hides or zens tool calls, keeping final replies | ui/src/remote/chat/MobileChatWorkspace.tsx:343 | local preference | all, zen, hidden | both | toolCallVisibility.test.tsx | reachable (RA:11386 chat view mount) |
| CH-049 | Chat | Subagent tasks show nested rows with running/completed/failed/cancelled/unverifiable status | ui/src/remote/chat/MobileChatComponents.tsx:1476 | referenceTypes.ts:140 tasks | 5 statuses | both | partKinds.test.tsx | reachable (RA:11386 chat view mount) |
| CH-050 | Chat | Proposed plan renders as a plan card with title | ui/src/remote/chat/MobileChatComponents.tsx:1447 | plan part | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-051 | Chat | Plan card copy copies plan text | ui/src/remote/chat/messages/planCard.tsx:95 | clipboard | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-052 | Chat | Long plans (>900 chars/20 lines) collapse with Show full | ui/src/remote/chat/messages/planCard.tsx:108 | local UI | collapsed | both | none found | reachable (RA:11386 chat view mount) |

## Chat: rich content and message actions
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| CH-053 | Chat | Code blocks are syntax highlighted | ui/src/remote/chat/messages/codeHighlight.tsx:1 | local UI | - | both | messages.test.tsx | reachable (RA:11386 chat view mount) |
| CH-054 | Chat | Code block copy button copies code | ui/src/remote/chat/messages/ChatCodeBlock.tsx:37 | clipboard | copied | both | messages.test.tsx | reachable (RA:11386 chat view mount) |
| CH-055 | Chat | Code block wrap toggle wraps long lines | ui/src/remote/chat/messages/ChatCodeBlock.tsx:30 | local UI | wrap, scroll | both | messages.test.tsx | reachable (RA:11386 chat view mount) |
| CH-056 | Chat | diff/patch fences color added and removed lines (no separate file-diff viewer in chat) | ui/src/remote/chat/messages/ChatCodeBlock.tsx:49 | local UI | - | both | messages.test.tsx | reachable (RA:11386 chat view mount) |
| CH-057 | Chat | Markdown tables render and copy as markdown | ui/src/remote/chat/messages/markdownTable.tsx:119 | clipboard | - | both | markdownTable.test.tsx | reachable (RA:11386 chat view mount) |
| CH-058 | Chat | Table copies/exports as CSV or HTML | ui/src/remote/chat/messages/markdownTable.tsx:136 | clipboard | - | both | markdownTable.test.tsx | reachable (RA:11386 chat view mount) |
| CH-059 | Chat | Mermaid fences render as diagrams in strict mode | ui/src/remote/chat/messages/mermaidBlock.tsx:60 | DOM render | rendered, error fallback | both | mermaidBlock.test.tsx | reachable (RA:11386 chat view mount) |
| CH-060 | Chat | Toggle between diagram and source | ui/src/remote/chat/messages/mermaidBlock.tsx:175 | local UI | code, diagram | both | mermaidBlock.test.tsx | reachable (RA:11386 chat view mount) |
| CH-061 | Chat | Math renders with KaTeX when the render-math preference is on | ui/src/remote/chat/messages/chatMath.tsx:1 | RA:11966 pref | on, off | both | chatMath.test.tsx | reachable (RA:11386 chat view mount) |
| CH-062 | Chat | File path links render as file buttons; tapping opens the file (line parsed) | ui/src/remote/chat/messages/markdownLinks.tsx:160 | POST worktree-file-read (RA:9102) | open, error | both | markdownLinks.test.tsx | reachable (RA:11386 chat view mount) |
| CH-063 | Chat | External links open outside the app | ui/src/remote/chat/messages/markdownLinks.tsx:185 | system browser | - | both | markdownLinks.test.tsx | reachable (RA:11386 chat view mount) |
| CH-064 | Chat | Tapping an image opens a lightbox | ui/src/remote/chat/messages/imageLightbox.tsx:88 | image route | loading | both | imageLightbox.test.tsx | reachable (RA:11386 chat view mount) |
| CH-065 | Chat | Lightbox zooms 0.25x-4x | ui/src/remote/chat/messages/imageLightbox.tsx:150 | local UI | - | both | imageLightbox.test.tsx | reachable (RA:11386 chat view mount) |
| CH-066 | Chat | Lightbox closes by button, backdrop or Escape | ui/src/remote/chat/messages/imageLightbox.tsx:88 | local UI | - | both | imageLightbox.test.tsx | reachable (RA:11386 chat view mount) |
| CH-067 | Chat | Lightbox saves/shares the image | ui/src/remote/chat/messages/imageLightbox.tsx:218 | anchor download (imageActions.ts:31); effect in mobile webview UNVERIFIED | error | both | imageActions.test.ts | reachable (RA:11386 chat view mount) |
| CH-068 | Chat | Lightbox copies the image to clipboard | ui/src/remote/chat/messages/imageLightbox.tsx:246 | ClipboardItem (imageActions.ts:54) | error | both | imageActions.test.ts | reachable (RA:11386 chat view mount) |
| CH-069 | Chat | 500ms long press on an image opens its actions | ui/src/remote/chat/messages/imageLightbox.tsx:335 | local UI | - | both | imageLightbox.test.tsx | reachable (RA:11386 chat view mount) |
| CH-070 | Chat | Context/long-press menu on a message copies it | ui/src/remote/chat/MobileChatMessage.tsx:282 | clipboard | copied | both | MobileChatMessage.reference.test.tsx | reachable (RA:11386 chat view mount) |
| CH-071 | Chat | Message action bar copy button copies the reply | ui/src/remote/chat/messages/MessageActionsBar.tsx:34 | clipboard | copied | both | MessageActionsBar.test.tsx | reachable (RA:11386 chat view mount) |
| CH-072 | Chat | Sent message shows "Read · time" receipt | ui/src/remote/chat/messages/MessageActionsBar.tsx:56 | receipt | read | both | MessageActionsBar.test.tsx | reachable (RA:11386 chat view mount) |
| CH-073 | Chat | Selecting assistant text offers cite, inserting a quote into the composer | ui/src/remote/chat/messages/AssistantSelectionToolbar.tsx:33 | DOM selection | selected | both | AssistantSelectionToolbar.test.tsx | reachable (RA:11386 chat view mount) |
| CH-074 | Chat | New assistant turns are announced to screen readers per announce level | ui/src/remote/chat/messages/announcer.tsx:1 | preference | off, on | both | none found | reachable (RA:11386 chat view mount) |
| CH-075 | Chat | Find in thread opens a bar and highlights matches | ui/src/remote/chat/messages/threadFind.tsx:60 | loaded messages | no matches | both | threadFind.test.tsx | reachable (RA:11386 chat view mount) |
| CH-076 | Chat | Find next/previous moves between matches | ui/src/remote/chat/messages/threadFind.tsx:145 | local UI | - | both | threadFind.test.tsx | reachable (RA:11386 chat view mount) |
| CH-077 | Chat | Cmd/Ctrl+F opens find (hardware keyboard) | ui/src/remote/chat/messages/threadFind.tsx:236 | local UI | - | both | threadFind.test.tsx | reachable (RA:11386); needs hardware keyboard |
| CH-078 | Chat | Timeline minimap jumps between turns | ui/src/remote/chat/messages/TimelineMinimap.tsx:1 | local UI | - | both | none found | phone-hidden (MobileChatWorkspace.tsx:415 pointer:fine and >=1024px) |
| CH-079 | Chat | Host refusal banner explains why chat is refused | ui/src/remote/chat/ChatHostRefusalBanner.tsx:1 | desktop IPC | refused | both | none found | desktop-only (only importer ui/src/components/DesktopChatPane.tsx:14) |
| CH-080 | Chat | HTML render frame exposes only a sandbox constant; nothing is rendered in phone chat | ui/src/remote/chat/messages/htmlRenderFrame.tsx:1 | - | - | both | none found | absent (no chat component renders it; file exports a constant only) |

## Chat: composer, sending, attachments
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| CH-081 | Composer | Typing fills a multiline textarea that grows to 220px | ui/src/remote/chat/composer/useComposerDraft.ts:81 | local UI | - | both | MobileChatComposer.g3Parity.probes.test.tsx | reachable (RA:11386 chat view mount) |
| CH-082 | Composer | On coarse pointer with keyboard open, Enter inserts a newline (no send) | ui/src/remote/chat/MobileChatComposer.tsx:317 | local UI | keyboard | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| CH-083 | Composer | IME composition Enter does not submit | ui/src/remote/chat/MobileChatComposer.tsx:362 | local UI | composing | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| CH-084 | Composer | Send button submits the prompt; user bubble appears optimistically | ui/src/remote/RemoteApp.tsx:8056 | POST reference-chat/{sid}/submit (RA:7500; path per referenceTypes.ts:758) | pending, refused, unknown | both | RemoteApp.referenceChat.test.tsx | reachable (RA:11386 chat view mount) |
| CH-085 | Composer | Refused send restores the draft and shows the reason (FORBIDDEN = view only) | ui/src/remote/RemoteApp.tsx:7680 | error code | refused, view-only | both | RemoteApp.referenceChat.test.tsx | reachable (RA:11386 chat view mount) |
| CH-086 | Composer | Unknown delivery outcome holds the message until user releases it | ui/src/remote/RemoteApp.tsx:7993 | local | unknown | both | referenceQueue.test.ts | reachable (RA:11386 chat view mount) |
| CH-087 | Composer | A held send can be undone within 5s | ui/src/remote/RemoteApp.tsx:8002 | local | held | both | none found | reachable (RA:11386 chat view mount) |
| CH-088 | Composer | Typing an answer while a prompt is pending answers it (ambiguous text is held) | ui/src/remote/RemoteApp.tsx:8056 | POST .../answer | held, confirm, choice | both | RemoteApp.parseChatPrompt.test.ts | reachable (RA:11386 chat view mount) |
| CH-089 | Composer | Sending with no running agent launches one with the message | ui/src/remote/RemoteApp.tsx:11448 | POST session launch | launching | both | none found | reachable (RA:11386 chat view mount) |
| CH-090 | Composer | Composer warning banner explains why sending is limited | ui/src/remote/RemoteApp.tsx:11529 | session state | warning | both | none found | reachable (RA:11386 chat view mount) |
| CH-091 | Composer | Drafts persist per target and restore on return | ui/src/remote/chat/draftStorage.ts:56 | localStorage ferryx.chatDraft. | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-092 | Composer | Drafts are removed on sign-out | ui/src/remote/chat/draftStorage.ts:161 | localStorage | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-093 | Composer | Up/Down arrows recall previous prompts | ui/src/remote/chat/MobileChatComposer.tsx:251 | sentPrompts (recallHistory.ts) | - | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| CH-094 | Composer | Cmd+S stashes the draft; stash menu restores (max 10) | ui/src/remote/chat/composer/useComposerAssists.ts:89 | localStorage ferryx.chat.composerStash:v1 | empty, full | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| CH-095 | Composer | Stash menu lists and restores/removes stashed drafts by touch | ui/src/remote/chat/composer/ComposerQueueTray.tsx:524 | localStorage | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-096 | Composer | Text over 120000 chars is refused with length error | ui/src/remote/chat/composer/composerLimits.ts:11 | local UI | length error | both | none found | reachable (RA:11386 chat view mount) |
| CH-097 | Composer | Large paste (>=32KiB) becomes "pasted text.txt" attachment | ui/src/remote/chat/composer/composerLimits.ts:41 | local UI | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-098 | Composer | Paste or drop of files attaches them | ui/src/remote/chat/composer/useComposerAssists.ts:329 | local UI | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-099 | Composer | Attach button opens multi-file picker | ui/src/remote/chat/MobileChatComposer.tsx:558 | file input (460) | - | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| CH-100 | Composer | Chosen files upload to the host staging area and are mentioned in the text | ui/src/remote/RemoteApp.tsx:7876 | POST reference-chat/{sid}/files (RA:7810) | uploading, aggregated errors | both | referenceFiles (RemoteApp.referenceChat.test.tsx) | reachable (RA:11386 chat view mount) |
| CH-101 | Composer | Files over size/turn/name/type limits are rejected with a message | ui/src/remote/chat/referenceFiles.ts:335 | client checks; name max 255 bytes :76, media :378 | rejected | both | none found | reachable (RA:11386 chat view mount) |
| CH-102 | Composer | Removing a staged file deletes it from host; referenced file removal is blocked | ui/src/remote/RemoteApp.tsx:7951 | DELETE files/{id} | blocked | both | none found | reachable (RA:11386 chat view mount) |
| CH-103 | Composer | Attaching while offline is refused | ui/src/remote/chat/MobileChatComposer.tsx:471 | local UI | offline | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| CH-104 | Composer | Citation chips show quoted text; comment can be edited or chip removed | ui/src/remote/chat/composer/ComposerQueueTray.tsx:577 | local | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-105 | Composer | Attachment preview tiles show and remove pending attachments | ui/src/remote/chat/composer/ComposerQueueTray.tsx:243 | local/staged | error (204) | both | none found | reachable (RA:11386 chat view mount) |
| CH-106 | Composer | Unsaved draft / warning with action is shown in tray | ui/src/remote/chat/composer/ComposerQueueTray.tsx:171 | local UI | warning | both | none found | reachable (RA:11386 chat view mount) |
| CH-107 | Composer | Typing @ suggests workspace files; choosing inserts a chip (max 25) | ui/src/remote/chat/composer/useComposerAssists.ts:131 | GET reference-chat/{sid}/workspace-files?q&limit (RA:8840; capability RA:8829) | loading, empty, unsupported | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| CH-108 | Composer | Typing # suggests threads; choosing inserts a reference | ui/src/remote/chat/composer/ComposerSuggestionMenus.tsx:54 | thread list | empty | both | none found | reachable (RA:11386 chat view mount) |
| CH-109 | Composer | Typing $ suggests PRs; choosing inserts a reference | ui/src/remote/chat/composer/useComposerAssists.ts:131 | PR list | empty | both | none found | reachable (RA:11386 chat view mount) |
| CH-110 | Composer | Typing / shows slash commands; choosing completes it | ui/src/remote/chat/composer/useComposerAssists.ts:269 | command list (menu ComposerSuggestionMenus.tsx:24) | empty | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| CH-111 | Composer | While agent runs, Stop needs two taps on touch | ui/src/remote/chat/composer/ComposerPrimaryControls.tsx:27 | POST .../stop (RA:7710) | armed, refused | both | none found | reachable (RA:11386 chat view mount) |
| CH-112 | Composer | Interrupt control stops the current turn | ui/src/remote/chat/composer/ComposerPrimaryControls.tsx:199 | stop/control | capability refused | both | none found | reachable (RA:11386 chat view mount) |
| CH-113 | Composer | Send while running queues a follow-up | ui/src/remote/chat/composer/ComposerPrimaryControls.tsx:212 | queue enqueue (RA:8136, capability; poll 2s RA:1688) | queued | both | referenceQueue.test.ts | reachable (RA:11386 chat view mount) |
| CH-114 | Composer | Steer sends text into the running turn | ui/src/remote/RemoteApp.tsx:8179 | steer | refused | both | none found | reachable (RA:11386 chat view mount) |
| CH-115 | Composer | Queued rows show queued/sending/unknown/failed states | ui/src/remote/chat/composer/ComposerQueueTray.tsx:317 | queue | 4 states | both | none found | reachable (RA:11386 chat view mount) |
| CH-116 | Composer | Queued item can be retried | ui/src/remote/chat/composer/ComposerQueueTray.tsx:360 | RA:8189 | failed | both | none found | reachable (RA:11386 chat view mount) |
| CH-117 | Composer | Queued item can be sent now | ui/src/remote/chat/composer/ComposerQueueTray.tsx:371 | RA:8189 | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-118 | Composer | Queued item can interrupt the running turn | ui/src/remote/chat/composer/ComposerQueueTray.tsx:382 | RA:8189 | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-119 | Composer | Queued item can be edited (also Alt+Up) | ui/src/remote/chat/composer/ComposerQueueTray.tsx:393 | useComposerAssists.ts:21 | editing | both | none found | reachable (RA:11386 chat view mount) |
| CH-120 | Composer | Queued item can be cancelled / discarded | ui/src/remote/chat/composer/ComposerQueueTray.tsx:417 | RA:8189 | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-121 | Composer | Queued-row Remove: handler not wired by RA | ui/src/remote/chat/composer/ComposerQueueTray.tsx:404 | onRemoveQueued | - | both | none found | UNVERIFIED (no onRemoveQueued passed at RA:11386-11615) |
| CH-122 | Composer | Held messages list toggles and each can be sent, edited or removed | ui/src/remote/chat/composer/ComposerQueueTray.tsx:433 | local held (scheduledSendQueue.ts) | held | both | none found | reachable (RA:11386 chat view mount) |
| CH-123 | Composer | Cmd+Shift+Enter sends oldest queued; Cmd+Enter uses alternate follow-up mode | ui/src/remote/chat/MobileChatComposer.tsx:251 | local UI | hardware keyboard | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |

## Chat: controls, pickers, decisions, navigation
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| CH-124 | Composer | Context ring shows context window usage | ui/src/remote/chat/composer/ComposerContextRing.tsx:10 | usage (MobileChatWorkspace.tsx:1120) | unknown, percent | both | none found | reachable (RA:11386 chat view mount) |
| CH-125 | Composer | Control-state notice is shown after model/permission change | ui/src/remote/chat/MobileChatComposer.tsx:495 | POST .../control (RA:8499) | notice, refused | both | none found | reachable (RA:11386 chat view mount) |
| CH-126 | Composer | Model picker changes the session model, with favorites | ui/src/remote/chat/composer/ComposerSettingPills.tsx:112 | POST .../control; model cache RA:8311 | loading, unavailable | both | ModelReasoningSheet.test.tsx | reachable (RA:11386 chat view mount) |
| CH-127 | Composer | Effort can be changed | ui/src/remote/chat/composer/ComposerSessionOptions.tsx:1 | control | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-128 | Composer | Execution mode / thinking / tune options can be changed | ui/src/remote/chat/composer/ComposerSessionOptions.tsx:1 | control | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-129 | Composer | Access mode selectable: supervised, auto-accept edits, auto, full access, plan | ui/src/remote/chat/composer/ComposerSettingPills.tsx:13 | control | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-130 | Composer | Cmd+Shift+A cycles permission mode | ui/src/remote/chat/MobileChatComposer.tsx:251 | control | hardware keyboard | both | none found | reachable (RA:11386 chat view mount) |
| CH-131 | Composer | Control pills open a bottom sheet on phone | ui/src/remote/chat/composer/ComposerControlPill.tsx:165 | local UI | open, closed | both | none found | reachable (RA:11386 chat view mount) |
| CH-132 | Model sheet | Effort slider sets low/standard/high/max | ui/src/remote/chat/ModelReasoningSheet.tsx:283 | launch prefs | - | both | ModelReasoningSheet.test.tsx | reachable (RA:11386 chat view mount) |
| CH-133 | Model sheet | Permission menu sets mode for next chat | ui/src/remote/chat/ModelReasoningSheet.tsx:307 | localStorage ferryx.mobile.preferred* (RA:11802) | - | both | ModelReasoningSheet.test.tsx | reachable (RA:11386 chat view mount) |
| CH-134 | Model sheet | Harness tabs switch agent for next chat | ui/src/remote/chat/ModelReasoningSheet.tsx:374 | installed agents RA:8339 | not installed | both | ModelReasoningSheet.test.tsx | reachable (RA:11386 chat view mount) |
| CH-135 | Model sheet | Favorites filter and search narrow models | ui/src/remote/chat/ModelReasoningSheet.tsx:427 | catalog | empty | both | ModelReasoningSheet.test.tsx | reachable (RA:11386 chat view mount) |
| CH-136 | Model sheet | Picking a model stores it for the next chat (default omo/standard/full-access) | ui/src/remote/RemoteApp.tsx:8213 | localStorage | - | both | ModelReasoningSheet.test.tsx | reachable (RA:11386 chat view mount) |
| CH-137 | Chat | Harness trigger opens model sheet on phone | ui/src/remote/RemoteApp.tsx:11395 | - | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-138 | New chat | Start tray launches a new agent chat | ui/src/remote/chat/ChatStartTray.tsx:15 | launch (RA:10259) | launching | both | none found | reachable (RA:11386 chat view mount) |
| CH-139 | New chat | Top-bar new chat starts a chat (only if host supports agent launch) | ui/src/remote/RemoteApp.tsx:10456 | launch | unsupported hidden | both | none found | reachable (RA:11386 chat view mount) |
| CH-140 | Chat | Launch status, retry and View terminal are shown on launch failure | ui/src/remote/RemoteApp.tsx:11346 | launch state (retry RA:10451) | launching, failed | both | none found | reachable (RA:11386 chat view mount) |
| CH-141 | Chat | Continuation strip offers continuing this conversation | ui/src/remote/chat/MobileChatWorkspace.tsx:427 | RA:8435 continuation | available | both | none found | reachable (RA:11386 chat view mount) |
| CH-142 | Chat | Continue in new pane creates a session | ui/src/remote/RemoteApp.tsx:8582 | POST /api/v1/sessions (TERMINAL_CONTINUE_V1) | unsupported, error | both | none found | reachable (RA:11386 chat view mount) |
| CH-143 | Decision | Approval card Accept answers approve | ui/src/remote/chat/ReferencePromptCard.tsx:605 | POST .../answer (RA:7756, card RA:8724) | pending, error (930) | both | none found | reachable (RA:11386 chat view mount) |
| CH-144 | Decision | Approval Decline, optionally with a note | ui/src/remote/chat/MobileChatComponents.tsx:582 | answer | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-145 | Decision | More options: cancel turn, or accept for session with warning | ui/src/remote/chat/messages/approvalMoreOptions.tsx:23 | answer | warning | both | none found | reachable (RA:11386 chat view mount) |
| CH-146 | Decision | Single-choice question: tapping an option answers | ui/src/remote/chat/ReferencePromptCard.tsx:677 | answer | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-147 | Decision | Multi-select question: tick boxes then submit | ui/src/remote/chat/ReferencePromptCard.tsx:634 | answer | submit (708) | both | none found | reachable (RA:11386 chat view mount) |
| CH-148 | Decision | Custom free-text answer | ui/src/remote/chat/ReferencePromptCard.tsx:764 | answer | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-149 | Decision | Typed confirm/cancel prompts | ui/src/remote/chat/ReferencePromptCard.tsx:845 | answer | - | both | none found | reachable (RA:11386 chat view mount) |
| CH-150 | Decision | Unsupported prompt shows fallback with Open terminal | ui/src/remote/chat/ReferencePromptCard.tsx:911 | local UI | fallback | both | none found | reachable (RA:11386 chat view mount) |
| CH-151 | Decision | Unknown answer outcome can be dismissed | ui/src/remote/chat/ReferencePromptCard.tsx:589 | local UI | unknown | both | none found | reachable (RA:11386 chat view mount) |
| CH-152 | Decision | Attach files to an answer: upload, fail, retry, remove | ui/src/remote/chat/promptAttach/ReferenceAnswerAttachments.tsx:47 | RA:8703 (limits referencePromptAttach.ts) | uploading, failed | both | none found | reachable (RA:11386 chat view mount) |
| CH-153 | Decision | Docked shelf keeps pending decision above composer; Later folds, Show restores | ui/src/remote/chat/DockedDecisionShelf.tsx:146 | prompts | folded | both | DockedDecisionShelf.test.tsx | reachable (RA:11386 chat view mount) |
| CH-154 | Decision | Pager moves between multiple pending decisions | ui/src/remote/chat/DockedDecisionShelf.tsx:206 | local UI | n of m | both | DockedDecisionShelf.test.tsx | reachable (RA:11386 chat view mount) |
| CH-155 | Decision | Digit keys/arrows/Escape control the shelf (hardware keyboard) | ui/src/remote/chat/DockedDecisionShelf.tsx:37 | local UI | - | both | DockedDecisionShelf.test.tsx | reachable (RA:11386 chat view mount) |
| CH-156 | Chat header | Phone checkout row shows branch/PR when present | ui/src/remote/chat/MobileChatWorkspace.tsx:1334 | worktree info | none hides | both | none found | reachable (RA:11386 chat view mount) |
| CH-157 | Chat header | Workspace chat header with PR/branch chips | ui/src/remote/chat/MobileChatWorkspace.tsx:1250 | - | - | both | none found | phone-hidden (RA:11410 showHeader=desktopSidebar) |
| CH-158 | Chat | Compact density is applied on phone | ui/src/remote/chat/ChatDensityContext.tsx:1 | local UI | mobile, desktop | both | ChatDesignContract.test.tsx | reachable (RA:11386 provider value) |
| CH-159 | Top bar | Back returns to phone home | ui/src/remote/chat/MobileTopBar.tsx:105 | - | - | both | none found | reachable (RA:11023; phoneHome RA:5531, account mode) |
| CH-160 | Top bar | Workspace picker opens | ui/src/remote/chat/MobileTopBar.tsx:116 | workspace model | - | both | none found | reachable (RA:11023) |
| CH-161 | Top bar | Session count/switcher opens session sheet | ui/src/remote/chat/MobileTopBar.tsx:135 | sessions | - | both | none found | reachable (RA:11023; canSwitch=phoneHome) |
| CH-162 | Top bar | Shows Working / Needs approval status | ui/src/remote/chat/MobileTopBar.tsx:159 | activity | working, approval | both | none found | reachable (RA:11023) |
| CH-163 | Top bar | Connection badge shows link state | ui/src/remote/chat/MobileTopBar.tsx:189 | connection | offline, reconnecting | both | none found | reachable (RA:11023) |
| CH-164 | Top bar | Attention indicator jumps to session needing attention | ui/src/remote/chat/MobileTopBar.tsx:275 | attention | - | both | none found | reachable (RA:11023) |
| CH-165 | Top bar | Toggle returns from terminal to chat | ui/src/remote/chat/MobileTopBar.tsx:308 | viewMode | - | both | none found | reachable (RA:11023) |
| CH-166 | Switcher | New chat / new terminal from sheet | ui/src/remote/chat/MobileSessionSwitcherSheet.tsx:66 | launch | - | both | MobileSessionSwitcherSheet.test.tsx | reachable (RA:11715) |
| CH-167 | Switcher | Tapping a tab switches session | ui/src/remote/chat/MobileSessionSwitcherSheet.tsx:160 | workspace mirror | active | both | MobileSessionSwitcherSheet.test.tsx | reachable (RA:11715) |
| CH-168 | Overflow | Search history opens search sheet when available | ui/src/remote/chat/MobileOverflowSheet.tsx:105 | RA:9545 | unavailable hidden | both | MobileOverflowSheet.test.tsx | reachable (RA:11738) |
| CH-169 | Overflow | Find in thread and open chat/terminal actions | ui/src/remote/chat/MobileOverflowSheet.tsx:105 | - | - | both | MobileOverflowSheet.test.tsx | reachable (RA:11738) |
| CH-170 | Overflow | New terminal/worktree, machines, browser, alerts, preview, appearance, sign-out (two-tap) items | ui/src/remote/chat/MobileOverflowSheet.tsx:296 | - | - | both | MobileOverflowSheet.test.tsx | phone-hidden when phoneHome (RA:11746-11757); shown on non-account phone |
| CH-171 | Overflow | Chat preferences: render math, tool-call visibility, announce level | ui/src/remote/RemoteApp.tsx:11955 | localStorage | - | both | MobileOverflowSheet.test.tsx | reachable (RA:11756) |
| CH-172 | Sheets | Bottom sheets dismiss by drag, backdrop, close or Escape | ui/src/remote/chat/MobileSheet.tsx:246 | local UI | - | both | MobileSheet.test.tsx | reachable (RA:11738) |
| CH-173 | Chat | Plan-limit notice is shown in place of home when limited | ui/src/remote/RemoteApp.tsx:11310 | account plan | limited | both | none found | reachable (RA:5531) |

## Voice
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| VO-001 | Composer | Mic button / Cmd+Shift+D starts dictation and inserts transcript into draft | ui/src/remote/chat/composer/useComposerAssists.ts:418 | see engine rows | recording, transcribing | both | MobileChatComposer.test.tsx | reachable (RA:11386 chat view mount) |
| VO-002 | Composer | Dictation uses host speech-to-text when host reports it available, else browser speech | ui/src/remote/chat/useMultiDictation.ts:184 | GET /api/v1/voice/status (RA:8871, :8909) | host, browser | both | none found | reachable (RA:11386 chat view mount) |
| VO-003 | Composer | Host path records audio and uploads for transcription | ui/src/remote/chat/useMultiDictation.ts:341 | POST /api/v1/voice/transcribe | recording, error | both | none found | reachable (RA:11386 chat view mount) |
| VO-004 | Composer | Unsupported or denied mic shows a dictation error | ui/src/remote/chat/useMultiDictation.ts:193 | getUserMedia/SpeechRecognition (mobile webview support UNVERIFIED) | unsupported, denied (MobileChatComposer.tsx:606) | both | none found | reachable (RA:11386 chat view mount) |
| VO-005 | Composer | Spoken dictionary hints ("heard => canonical") correct transcripts | ui/src/remote/chat/useMultiDictation.ts:38 | local dictionary (100 entries, 64 chars) | - | both | none found | UNVERIFIED (editor only in MultiTargetVoiceSheet.tsx:315, unmounted) |
| VO-006 | Composer | Dictation result is discarded if target changes or surface is suspended | ui/src/remote/chat/useMultiDictation.ts:436 | RA:11580 fence | fenced | both | none found | reachable (RA:11386 chat view mount) |
| VO-007 | Multi voice | Select several target sessions for one dictated message | ui/src/remote/chat/MultiTargetVoiceSheet.tsx:214 | - | selected | both | none found | phone-hidden/dead: only mounted at RC RemoteSessionList.tsx:1115 behind sessionVoice prop; no non-test caller passes it |
| VO-008 | Multi voice | Edit transcript and dictate with mic | ui/src/remote/chat/MultiTargetVoiceSheet.tsx:238 | STT | recording | both | none found | phone-hidden/dead (ui/src/remote/RemoteSessionList.tsx:1115) |
| VO-009 | Multi voice | Choose send mode (now, after turn, in N minutes, default 10) | ui/src/remote/chat/MultiTargetVoiceSheet.tsx:276 | local schedule | - | both | none found | phone-hidden/dead (ui/src/remote/RemoteSessionList.tsx:1115) |
| VO-010 | Multi voice | Per-target send outcomes and retry failed | ui/src/remote/chat/MultiTargetVoiceSheet.tsx:297 | ui/src/remote/chat/useMultiDictation.ts:495 | partial failure | both | none found | phone-hidden/dead (ui/src/remote/RemoteSessionList.tsx:1115) |
| VO-011 | Voice conversation | With empty composer, primary button starts voice conversation | ui/src/remote/chat/composer/ComposerPrimaryControls.tsx:227 | voice port RA:8871 | available/hidden | both | voiceConversation.test.ts | reachable (RA:11459 voiceConversation prop) |
| VO-012 | Voice conversation | Turn-by-turn: record, processing, spoken reply | ui/src/components/supervisor/VoiceConversationButton.tsx:49 | POST /api/v1/voice/transcribe + /speak; useVoiceConversation.ts:16 | idle, recording, working, playing | both | voiceConversation.test.ts | reachable (RA:11459) |
| VO-013 | Voice conversation | Live full-duplex mode streams audio both ways | ui/src/components/supervisor/VoiceConversationButton.tsx:49 | /api/v1/voice/live/capabilities,sessions,{id}/stop, WS /live/{id} | live, reconnecting | both | liveVoiceClient.test.ts | reachable (RA:11459; RA:8895) |
| VO-014 | Voice conversation | Live captions show what was said | ui/src/components/supervisor/VoiceConversationButton.tsx:186 | live events | - | both | none found | reachable (RA:11459) |
| VO-015 | Voice conversation | Connection loss reconnects | ui/src/components/supervisor/VoiceConversationButton.tsx:147 | live WS | reconnecting | both | none found | reachable (RA:11459) |
| VO-016 | Voice conversation | Tap stop ends conversation | ui/src/components/supervisor/VoiceConversationButton.tsx:315 | stop route | - | both | none found | reachable (RA:11459) |
| VO-017 | Voice conversation | Inside mobile shell, capture/playback use native audio so it survives screen-off and car Bluetooth; falls back to web | ui/src/lib/liveVoiceClient.ts:982 | native_live_audio_start/stop (mobile/src-tauri/src/lib.rs:115) | native, fallback | both | liveVoiceClient.test.ts | reachable (RA:8895, RA:5781) |
| VO-018 | Recording | Mic capture gates silence (VAD) and refuses with coded errors | ui/src/lib/voiceCallPort.ts:111 | getUserMedia | VOICE_MIC_REFUSED etc | both | voiceCallPort.test.ts | reachable (RA:5749) |
| VO-019 | Call | Call button on supervisor home opens call surface | ui/src/components/supervisor/SupervisorCallButton.tsx:68 | phoneCall port (RA:5749) | hidden when not ready or noCall | both | voiceCall.test.ts | reachable account mode (RA:5531; PhoneSupervisorHome.tsx:728) |
| VO-020 | Call | Orb tap listens, stops, or barges in over playback | ui/src/components/supervisor/VoiceCallSurface.tsx:474 | voice call (native_live_audio_barge_in) | listening, speaking | both | voiceCall.test.ts | reachable (PhoneSupervisorHome.tsx:728) |
| VO-021 | Call | Mute toggles mic | ui/src/components/supervisor/VoiceCallSurface.tsx:495 | native_live_audio_set_muted | muted | both | voiceCall.test.ts | reachable (PhoneSupervisorHome.tsx:728) |
| VO-022 | Call | Type a message instead of speaking | ui/src/components/supervisor/VoiceCallSurface.tsx:512 | typed input (native port returns false for typed text liveVoiceClient.ts:1052) | send failure | both | none found | reachable (PhoneSupervisorHome.tsx:728) |
| VO-023 | Call | Transcript of the call is shown | ui/src/components/supervisor/VoiceCallSurface.tsx:687 | events | - | both | voiceCall.test.ts | reachable (PhoneSupervisorHome.tsx:728) |
| VO-024 | Call | Tool activity status is shown | ui/src/components/supervisor/VoiceCallSurface.tsx:653 | events | running | both | none found | reachable (PhoneSupervisorHome.tsx:728) |
| VO-025 | Call | Decision resolved by voice shows notice | ui/src/components/supervisor/VoiceCallSurface.tsx:663 | events | resolved | both | none found | reachable (PhoneSupervisorHome.tsx:728) |
| VO-026 | Call | Unavailable and reconnecting states are shown | ui/src/components/supervisor/VoiceCallSurface.tsx:591 | capabilities | unavailable, reconnecting | both | none found | reachable (PhoneSupervisorHome.tsx:728) |
| VO-027 | Call | Timer shows and End hangs up | ui/src/components/supervisor/VoiceCallSurface.tsx:740 | stop | ended | both | voiceCall.test.ts | reachable (PhoneSupervisorHome.tsx:728) |
| VO-028 | Call | Animated pixel canvas reflects call state | ui/src/components/supervisor/PixelCallCanvas.tsx:1 | audio level | - | both | none found | reachable (imported by VoiceCallSurface.tsx:26) |
| VO-029 | Speech engine | No speech-engine download exists on phone (no STT model download in ui/src or mobile/src-tauri) | ui/src/remote/chat/useMultiDictation.ts:184 | none (grep) | - | both | none found | absent, UNVERIFIED beyond grep |
| VO-030 | Settings | Host voice provider key setup | ui/src/components/settings/VoiceSection.tsx:59 | cmd_voice_call_set_key, cmd_voice_live_* | - | both | VoiceSection.test.tsx | desktop-only (Tauri host commands, settings component not imported by remote) |
| VO-031 | CarPlay | CarPlay root lists Talk to supervisor and blocked decisions; tapping starts | mobile/ios-templates/CarPlay/CarPlayConversation.swift:764 | car_bridge status | pending count | iOS | none found | opt-in build only (mobile/scripts/init-ios.mjs:44 FERRYX_CARPLAY=1) |
| VO-032 | CarPlay | Starting speaks sign-in / host errors, else runs live voice with turn-based fallback | mobile/ios-templates/CarPlay/CarPlayConversation.swift:123 | transport.status, live PCM | not signed in, mic denied, error | iOS | none found | FERRYX_CARPLAY=1 (init-ios.mjs:44) |
| VO-033 | CarPlay | Reads each pending decision aloud and takes spoken option / repeat / skip / stop | mobile/ios-templates/CarPlay/CarPlayConversation.swift:431 | listDecisions + answer (CarPlayPanel.swift:185) | silence, timeout | iOS | none found | FERRYX_CARPLAY=1 (init-ios.mjs:44) |
| VO-034 | CarPlay | Free-form spoken turns to supervisor with spoken replies | mobile/ios-templates/CarPlay/CarPlayConversation.swift:613 | sendTurn chat thread (CarPlayPanel.swift:227) | standby, unreachable, timeout | iOS | none found | FERRYX_CARPLAY=1 (init-ios.mjs:44) |
| VO-035 | Android Auto | Shows supervisor conversation and pending decisions with Refresh; signed-out message | mobile/android-templates/auto/SupervisorConversationScreen.kt:82 | car bridge (CarRustBridge.kt) | loading, signed out | Android | mobile/android-templates/tests/CarAutoTest.kt | installed by mobile/scripts/android-patches.mjs:766 |
| VO-036 | Android Auto | Voice reply in car sends to supervisor | mobile/android-templates/auto/SupervisorConversationScreen.kt:189 | car bridge | - | Android | CarAutoTest.kt | android-patches.mjs:766 |
| VO-037 | Android Auto | Notification reply/mark-read answers decisions (select, repeat, skip) | mobile/android-templates/auto/AutoReplyReceiver.kt:124 | car bridge answer | error, control | Android | CarAutoTest.kt | android-patches.mjs:766 |
| VO-038 | Android Auto | Live voice runs in a microphone foreground service with audio routing | mobile/android-templates/auto/LiveVoiceForegroundService.kt:55 | car_bridge/live_session.rs | running, stopped | Android | none found | reachable (android-patches.mjs:773-835) |
| VO-039 | Car | Phone syncs credentials to car surfaces and clears them on sign-out | mobile/src-tauri/src/lib.rs:111 | write/clear_carplay_credentials, sync/clear_car_credentials | - | both | none found | native command registered (lib.rs:111-114) |

## Supervisor: home shell, decisions, feed
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| SV-001 | Phone home | Supervisor tab of phone home hosts the supervisor screen | ui/src/remote/home/PhoneHomeView.tsx:73 | panel props RA:10837 | keyed by bot | both | PhoneHomeView.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-002 | Phone home | Ready supervisor shows chat as the home screen | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:773 | GET /api/v1/supervisor, /supervisor/panel | chatFirst when ready (266) | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-003 | Phone home | Checking state shown while computers are probed | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:954 | panel state | loading | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-004 | Phone home | Missing/offline panel explanation appears as a notice | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:873 | panel state | missing | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-005 | Phone home | Setup card offers Turn on; errors and pending shown | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:875 | POST /api/v1/supervisor/setup (RA:5643) | setupRequired, pending, error | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-006 | Phone home | Paused notice with Resume | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:889 | POST /supervisor/pause | paused | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-007 | Phone home | Notice lists machines not supervised | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:902 | panel | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-008 | Phone home | Action errors and confirmations appear as messages | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:905 | action result | error, notice | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-009 | Phone home | Lease notices (standby, no supervisor host, decision gone) appear in feed | ui/src/remote/RemoteApp.tsx:5663 | hub state | standby, gone | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-010 | Phone home | Archived goals can be adopted | ui/src/remote/supervisorPanel/leaseFeed.tsx:42 | POST adopt-archived | pending, error | both | leaseFeed.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-011 | Phone home | Waiting session card shows host, reason, chips and Open terminal | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:795 | panel decisions/sessions | waiting, stopped | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-012 | Phone home | Session triage menu: done, snooze 1h, snooze until 09:00 | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:388 | triage port RA:5604 | snoozed | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-013 | Phone home | Held draft indicator can be cleared | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:374 | held draft | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-014 | Phone home | Handling card shows current work with delayed Stop (cancel or stop now) | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:828 | POST /api/v1/sessions/{ref}/stop | countdown | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-015 | Phone home | Action log entries show in feed with Why and Undo | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:843 | POST actions/{id}/undo | undone | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-016 | Phone home | Resume bar returns to the last open session | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:912 | local | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-017 | Phone home | Header is hidden while a chat thread is open | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:924 | local UI | thread | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-018 | Phone home | Menu Pause/Resume supervisor | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:453 | POST /supervisor/pause | pausing | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-019 | Phone home | Menu New session goes to Worktrees tab | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:460 | nav | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-020 | Phone home | Menu opens All sessions, Done today, Rules, Agents, Conversation subviews | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:461 | - | conversation only if messages | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-021 | Phone home | Account entry opens account sheet (no appearance entry: panel passes no onOpenAppearance) | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:475 | RA:10858 | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-022 | Phone home | Deep link to a decision selects supervisor tab; expired link shows notice | ui/src/remote/RemoteApp.tsx:9441 | push deep link | expired | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-023 | Phone home | While panel is on screen, push notifications for it are suppressed | ui/src/remote/RemoteApp.tsx:9512 | presence | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-024 | Decisions | Pending decisions dock above chat composer, labelled by session and host, blocking tinted | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:774 | panel decisions | blocking, approval, question | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-025 | Decisions | Answer an option on a live decision | ui/src/components/supervisorPanel/LiveDecision.tsx:45 | POST supervisor decisions/{ref}/answer | pending, error | both | LiveDecision.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-026 | Decisions | Reply with free text when host supports decisionReply | ui/src/components/supervisorPanel/DecisionCard.tsx:195 | actions.reply | unsupported hidden | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-027 | Decisions | Decision command can be expanded | ui/src/components/supervisorPanel/DecisionCard.tsx:88 | local UI | collapsed | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-028 | Decisions | Decision command can be copied | ui/src/components/supervisorPanel/DecisionCard.tsx:100 | clipboard | copied | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-029 | Decisions | Guard warning and repeat-ask badge are shown | ui/src/components/supervisorPanel/DecisionCard.tsx:146 | local UI | repeat (164) | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-030 | Decisions | Queued answer can be cancelled or sent now | ui/src/components/supervisorPanel/DecisionCard.tsx:493 | local grace | queued | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-031 | Decisions | Open terminal from a decision | ui/src/components/supervisorPanel/DecisionCard.tsx:457 | RA:10561 | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-032 | Decisions | Inbox ask decision can be answered | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:293 | inbox | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-033 | Decisions | Secret request: share after biometric, sealed to requester | ui/src/components/supervisorPanel/SecretRequestCard.tsx:210 | native biometric::secret_approve_and_seal | key mismatch (162), error | both | SecretRequestCard.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-034 | Decisions | Secret request: type a new secret value in a password field | ui/src/components/supervisorPanel/SecretRequestCard.tsx:188 | local | - | both | SecretRequestCard.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-035 | Decisions | Secret request can be denied | ui/src/components/supervisorPanel/SecretRequestCard.tsx:221 | deny | denied (PhoneSupervisorHome.tsx:320) | both | SecretRequestCard.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-036 | Call | Call button appears when ready and a call host exists | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:728 | RA:5749 | noCall hidden | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-037 | Session strip | Session screen shows supervisor strip for a supervised session | ui/src/remote/home/SupervisorSessionStrip.tsx:75 | RA:11057 | acting, held, paused, approval, left, watching | both | SupervisorSessionStrip.test.tsx | reachable account mode (RA:11057) |
| SV-038 | Session strip | Open supervisor chat from strip | ui/src/remote/home/SupervisorSessionStrip.tsx:114 | local UI | - | both | SupervisorSessionStrip.test.tsx | reachable (RA:11057) |
| SV-039 | Session strip | Take over control from supervisor; retry on failure | ui/src/remote/home/SupervisorSessionStrip.tsx:133 | pause session | failed | both | SupervisorSessionStrip.test.tsx | reachable (RA:11057) |
| SV-040 | Session strip | Resume supervisor | ui/src/remote/home/SupervisorSessionStrip.tsx:149 | pause route | failed | both | SupervisorSessionStrip.test.tsx | reachable (RA:11057) |
| SV-041 | Session strip | Answer focuses the terminal input | ui/src/remote/home/SupervisorSessionStrip.tsx:160 | local UI | - | both | SupervisorSessionStrip.test.tsx | reachable (RA:11057) |
| SV-042 | Session strip | Pause supervisor for this session | ui/src/remote/home/SupervisorSessionStrip.tsx:172 | pause route | failed | both | SupervisorSessionStrip.test.tsx | reachable (RA:11057) |

## Supervisor: chat, history, memory, models, bots
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| SV-043 | Supervisor chat | Send a message to the supervisor and see the reply stream in thread | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:926 | GET/POST /api/v1/supervisor/chat/threads via PhoneChatPanel | reconnecting | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-044 | Supervisor chat | Chat routes to the machine holding the supervisor lease; unreachable holder shows reconnecting | ui/src/remote/supervisorChat/PhoneChatPanel.tsx:200 | usePhoneChatTransport.ts:53 | unreachable | both | PhoneChatPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-045 | Supervisor chat | Message held while offline is delivered later | ui/src/remote/supervisorChat/PhoneChatPanel.tsx:116 | client | held | both | PhoneChatPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-046 | Supervisor chat | Held message can be cancelled; sent-anyway is labelled | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:326 | client | held, sent anyway | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-047 | Supervisor chat | Unsent message is marked unsent | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:364 | client | unsent | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-048 | Supervisor chat | Message origin is labelled | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:302 | transcript | - | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-049 | Supervisor chat | Empty state shows reconnecting when host unreachable | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:634 | local UI | empty, reconnecting | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-050 | Supervisor chat | Session list switches between supervisor sessions | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:451 | client.supervisorSessions | list | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-051 | Supervisor chat | New supervisor session can be opened | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:397 | client.supervisorOpenSession | error | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-052 | Supervisor chat | Agent/model for a session can be changed | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:405 | client.supervisorChoose | error | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-053 | Supervisor chat | Start the supervisor | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:524 | POST /supervisor/start via PhoneChatPanel.tsx:89 | error | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-054 | Supervisor chat | Stop the supervisor | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:524 | session stop verb | error | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-055 | Supervisor chat | Read-only banner and disabled controls | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:551 | local UI | readOnly (phone passes false, PhoneChatPanel.tsx:224) | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-056 | Supervisor chat | Harness list load failure is shown | ui/src/components/supervisorChat/SupervisorChatSurface.tsx:262 | client.listHarnesses | error | both | SupervisorChatSurface.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-057 | History | Past chats list loads; failure offers retry | ui/src/components/supervisorChat/SupervisorHistory.tsx:205 | client.listThreads | error, empty (259) | both | SupervisorHistory.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-058 | History | Search past chats by title/content | ui/src/components/supervisorChat/SupervisorHistory.tsx:229 | client.threadDetail | no match | both | SupervisorHistory.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-059 | History | Open a past chat and read its turns | ui/src/components/supervisorChat/SupervisorHistory.tsx:268 | client.threadDetail | loading, error | both | SupervisorHistory.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-060 | History | Back closes history | ui/src/components/supervisorChat/SupervisorHistory.tsx:216 | local UI | - | both | SupervisorHistory.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-061 | History | Continue a past chat in a terminal pane; refusals explained | ui/src/components/supervisorChat/SupervisorHistory.tsx:318 | client.continueThread | agent not installed, done | both | SupervisorHistory.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-062 | Memory | Synced memories list with search | ui/src/components/supervisorChat/SyncedMemoryDrawer.tsx:201 | client.queryMemories /supervisor/memories | loading, empty, error | both | SyncedMemoryDrawer.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-063 | Memory | Filter by scope: all, project, thread | ui/src/components/supervisorChat/SyncedMemoryDrawer.tsx:217 | query | scopes | both | SyncedMemoryDrawer.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-064 | Memory | Forget a memory | ui/src/components/supervisorChat/SyncedMemoryDrawer.tsx:271 | DELETE memories/{id} | error | both | SyncedMemoryDrawer.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-065 | Memory | Add a memory with chosen scope | ui/src/components/supervisorChat/SyncedMemoryDrawer.tsx:293 | client.putMemory | error | both | SyncedMemoryDrawer.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-066 | Memory | User-edited memories are badged; updates arrive live | ui/src/components/supervisorChat/SyncedMemoryDrawer.tsx:265 | client.subscribe | edited | both | SyncedMemoryDrawer.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-067 | Memory | Memory sync problems and absent harnesses are listed per identity | ui/src/components/supervisorChat/MemorySyncStatus.tsx:134 | sync status | problem, absent | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-068 | Details | Details button opens activity inspector with PRs, rules, memory/routines settings, transcript | ui/src/remote/supervisorChat/PhoneChatPanel.tsx:171 | activityContent | empty | both | PhoneChatPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-069 | Details | Inspector tabs Activity, Memory, Harnesses | ui/src/components/supervisorPanel/SupervisorSidePanel.tsx:445 | - | unavailable (486) | both | SupervisorSidePanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-070 | Details | Sheet can be closed | ui/src/components/supervisorPanel/SupervisorSidePanel.tsx:536 | local UI | - | both | SupervisorSidePanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-071 | Harnesses | Harness list shows Ready / Not installed / Off | ui/src/components/supervisorPanel/SupervisorSidePanel.tsx:287 | client.listHarnesses | loading, empty, error | both | SupervisorSidePanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-072 | Harnesses | MCP servers listed (not yet used) and can be removed | ui/src/components/supervisorPanel/SupervisorSidePanel.tsx:362 | listMcpServers/deleteMcpServer /supervisor/mcp-servers | unsupported, error | both | SupervisorSidePanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-073 | Model picker | Search models across harnesses | ui/src/components/supervisorChat/SupervisorModelPicker.tsx:442 | local UI | no results | both | SupervisorModelPicker.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-074 | Model picker | Choose harness and model | ui/src/components/supervisorChat/SupervisorModelPicker.tsx:362 | models | harness unavailable (455) | both | SupervisorModelPicker.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-075 | Model picker | Star/unstar favorite models | ui/src/components/supervisorChat/SupervisorModelPicker.tsx:385 | localStorage | no starred | both | SupervisorModelPicker.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-076 | Model picker | Set reasoning effort | ui/src/components/supervisorChat/SupervisorModelPicker.tsx:182 | local UI | - | both | SupervisorModelPicker.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-077 | Bots | Bot switcher opens bot list | ui/src/components/supervisorBots/BotSwitcher.tsx:188 | GET /api/v1/supervisor/bots | list notice (210) | both | BotSwitcher.test.tsx | reachable account mode, touch (RA:5665) |
| SV-078 | Bots | Choose a bot to view it (does not move it); running/waiting counts shown | ui/src/components/supervisorBots/BotSwitcher.tsx:265 | bots | warning (287) | both | BotSwitcher.test.tsx | reachable (RA:5665) |
| SV-079 | Bots | Host a bot on this computer with confirm | ui/src/components/supervisorBots/BotSwitcher.tsx:319 | bots route | busy | both | BotSwitcher.test.tsx | reachable (RA:5665) |
| SV-080 | Bots | Stop hosting a bot with confirm | ui/src/components/supervisorBots/BotSwitcher.tsx:307 | bots route | busy | both | BotSwitcher.test.tsx | reachable (RA:5665) |
| SV-081 | Bots | Move a bot to another machine with confirm | ui/src/components/supervisorBots/BotSwitcher.tsx:332 | bots route | error (239) | both | BotSwitcher.test.tsx | reachable (RA:5665) |
| SV-082 | Bots | Create a new named bot | ui/src/components/supervisorBots/BotSwitcher.tsx:357 | bots route | error | both | BotSwitcher.test.tsx | reachable (RA:5665) |

## Supervisor: subviews (sessions, activity, agents/tasks, rules, memory, routines)
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| SV-083 | Sessions | Filter sessions: all / waiting / running / finished | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:1008 | panel | empty | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-084 | Sessions | Tap a session row to open its terminal | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:487 | RA:10561 | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-085 | Sessions | Start a session from the sessions header | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:1000 | nav | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-086 | Subviews | Back returns to supervisor home | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:175 | local UI | - | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-087 | Subviews | Pull to refresh reloads panel and machines | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:983 | RA:10852 onRefresh | refreshing | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-088 | Activity | In-progress items with stop | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:1041 | stop route | countdown | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-089 | Activity | Earlier-today log with undo | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:1070 | undo route | undone | both | PhoneSupervisorHome.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-090 | Conversation | Supervisor transcript rows with report link | ui/src/components/supervisorPanel/TranscriptSection.tsx:37 | transcript?cursor | empty | both | TranscriptSection.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-091 | Conversation | Open a report in the viewer | ui/src/components/supervisorPanel/ReportViewer.tsx:1 | report | - | both | ReportViewer.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-092 | Conversation | Export the conversation to a file | ui/src/components/supervisorPanel/TranscriptSection.tsx:91 | exportFile | status, error | both | TranscriptSection.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-093 | PRs | Pull requests list with check counts; outage shown | ui/src/components/supervisorPanel/PrSection.tsx:263 | GET /api/v1/supervisor/prs | outage, empty | both | PrSection.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-094 | PRs | Expand checks and open a check link | ui/src/components/supervisorPanel/PrSection.tsx:142 | system browser | - | both | PrSection.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-095 | PRs | Ask supervisor about a failing check / hand PR over | ui/src/components/supervisorPanel/PrSection.tsx:147 | actions | pending, error | both | PrSection.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-096 | Agents | Stop or resume all orchestration | ui/src/components/supervisorPanel/OrchestrationPanel.tsx:212 | POST orchestration op stop/resume | pending | both | OrchestrationPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-097 | Agents | Goals with their parts are listed | ui/src/components/supervisorPanel/OrchestrationPanel.tsx:252 | orchestration view | - | both | OrchestrationPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-098 | Agents | Messengers, core status and harnesses are shown | ui/src/components/supervisorPanel/OrchestrationPanel.tsx:370 | view | warning | both | OrchestrationPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-099 | Agents | Numeric settings can be saved | ui/src/components/supervisorPanel/orchestrationParts.tsx:1 | op save | refusal | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-100 | Agents | Account-limit harness and account id can be set; rule actions | ui/src/components/supervisorPanel/OrchestrationPanel.tsx:610 | op | refusal | both | OrchestrationPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-101 | Tasks | Backlog list; pause/resume backlog; blocked reason | ui/src/components/supervisorPanel/BacklogSection.tsx:75 | op setBacklogPaused | blocked | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-102 | Tasks | Change a backlog item priority | ui/src/components/supervisorPanel/BacklogSection.tsx:158 | op | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-103 | Tasks | Cancel a backlog item with two-step confirm | ui/src/components/supervisorPanel/TwoStepConfirm.tsx:1 | op | confirm | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-104 | Tasks | Answer a backlog item's question | ui/src/components/supervisorPanel/BacklogSection.tsx:207 | op | pending | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-105 | Deliveries | Deliveries list with PR link | ui/src/components/supervisorPanel/DeliveriesSection.tsx:226 | view | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-106 | Deliveries | Retry a failed delivery | ui/src/components/supervisorPanel/DeliveriesSection.tsx:257 | op retryDelivery | refusal | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-107 | Deliveries | Approve or decline delivery (decline two-step) | ui/src/components/supervisorPanel/DeliveriesSection.tsx:293 | op | pending | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-108 | Rules | Toggle a supervisor rule | ui/src/components/supervisorPanel/SupervisorRulesList.tsx:324 | actions.converse instruction | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-109 | Rules | Edit a rule's minutes value | ui/src/components/supervisorPanel/SupervisorRulesList.tsx:302 | converse | editing | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-110 | Rules | Add a custom rule | ui/src/components/supervisorPanel/SupervisorRulesList.tsx:451 | converse | adding | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-111 | Memory page | Per-project switch to give decisions to agents | ui/src/components/supervisor/ProjectMemorySwitches.tsx:60 | GET/POST /api/v1/supervisor/project-memory | error | both | ProjectMemorySwitches.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-112 | Settings | Supervisor settings show view-only / unsupported / offline states | ui/src/remote/supervisorPanel/PhoneSupervisorSettings.tsx:100 | capability supervisorSettingsV1 | viewOnly, unsupported, offline | both | PhoneSupervisorSettings.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-113 | Routines | Routines list scheduled jobs and refresh | ui/src/components/automations/AutomationsPanel.tsx:479 | POST /api/v1/supervisor/cron | loading, error | both | AutomationsPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-114 | Routines | Install a preset routine | ui/src/components/automations/CronPresetGallery.tsx:80 | installPreset | dedupe | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-115 | Routines | Create a custom routine (schedule, name, workspace, prompt) | ui/src/components/automations/AutomationsPanel.tsx:371 | createJob | validation | both | AutomationsPanel.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-116 | Routines | Pause or resume a routine | ui/src/components/automations/CronJobRow.tsx:169 | pauseJob/resumeJob | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-117 | Routines | Run a routine now | ui/src/components/automations/CronJobRow.tsx:196 | triggerJob | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-118 | Routines | Delete a routine | ui/src/components/automations/CronJobRow.tsx:209 | deleteJob | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-119 | Routines | Run history with refresh | ui/src/components/automations/CronRunHistory.tsx:73 | listRuns limit 50 | empty | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |

## Supervisor: phone-hidden, desktop-only, and shared building blocks
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| SV-120 | Legacy home | Decision card pager with 48px swipe | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:576 | panel | n of m | both | PhoneSupervisorHome.test.tsx | phone-hidden: non-chat home renders only without props.chat (PhoneSupervisorHome.tsx:773; chat always set in phoneHome RA:5561) |
| SV-121 | Legacy home | Running preview of 3 with See all, and section nav rows | ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx:656 | panel | - | both | PhoneSupervisorHome.test.tsx | phone-hidden: non-chat home renders only without props.chat (PhoneSupervisorHome.tsx:773; chat always set in phoneHome RA:5561) |
| SV-122 | Legacy home | Non-chat composer: tell supervisor, @ sessions, send, reply | ui/src/components/supervisorPanel/Composer.tsx:188 | POST converse | error | both | none found | UNVERIFIED (PhoneSupervisorHome.tsx:1133; non-chat branch) |
| SV-123 | Wide | Sidebar supervisor panel on wide account layouts (status, rules) | ui/src/remote/supervisorPanel/WidePanel.tsx:89 | panel | - | both | none found | phone-hidden (RA:9501) |
| SV-124 | Wide | Full panel surface: needs you, in progress, sessions, composer | ui/src/components/supervisorPanel/PanelSurface.tsx:229 | panel | - | both | none found | phone-hidden (RA:9501 via WidePanel) |
| SV-125 | Wide | Panel status line | ui/src/components/supervisorPanel/StatusLine.tsx:1 | panel | - | both | none found | phone-hidden (PanelSurface.tsx:25) |
| SV-126 | Wide | Rules summary line | ui/src/components/supervisorPanel/RulesLine.tsx:1 | panel | - | both | none found | phone-hidden (PanelSurface.tsx:21) |
| SV-127 | Wide | Blocker summary lines open a session | ui/src/components/supervisorPanel/BlockerSummary.tsx:43 | panel | expand | both | none found | phone-hidden (importers: WidePanel.tsx:10 (RA:9501), PanelSurface.tsx:17, desktop) |
| SV-128 | Wide | Action log section with show all | ui/src/components/supervisorPanel/ActionLog.tsx:141 | log | - | both | none found | LogLine reachable (PhoneSupervisorHome.tsx:843); section wide-only |
| SV-129 | Wide | Lease cards and adopt goals | ui/src/remote/supervisorPanel/leaseCards.tsx:33 | hub | - | both | leaseCards.test.tsx | phone-hidden (RA:5662) |
| SV-130 | Wide | Lease status notices and adoptable goals card | ui/src/components/supervisorPanel/LeaseStatus.tsx:96 | hub | - | both | none found | phone-hidden (RA:5662) |
| SV-131 | Shared | Session rows with delivery and snoozed pills, scheduled-send menu, held rows | ui/src/components/supervisorPanel/Rows.tsx:129 | panel | snoozed, held | both | none found | UNVERIFIED per element on phone |
| SV-132 | Shared | Overflow menu and action feedback line | ui/src/components/supervisorPanel/controls.tsx:80 | local UI | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-133 | Shared | Supervisor message bubble wrapper in feed | ui/src/components/supervisorPanel/SupervisorEvent.tsx:1 | local UI | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-134 | Shared | Session status glyph | ui/src/components/supervisorPanel/StatusGlyph.tsx:1 | local UI | needs, working, failed | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-135 | Shared | Setup card button | ui/src/components/supervisorPanel/SetupCard.tsx:35 | turnOn | blocked (29) | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-136 | Shared | Column/pane frame and identity | ui/src/components/supervisorPanel/SupervisorFrame.tsx:1 | local UI | - | both | none found | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-137 | Shared | Supervisor avatar | ui/src/components/supervisorPanel/SupervisorAvatar.tsx:1 | local UI | - | both | SupervisorAvatar.test.tsx | reachable, account mode only (RA:5531, RA:5534, RA:5561) |
| SV-138 | Shared | Reconnecting state with Open machine settings | ui/src/components/supervisorPanel/SupervisorReconnecting.tsx:41 | local UI | reconnecting | both | none found | reachable account mode (PhoneSupervisorHome.tsx:69, BotSwitcher.tsx:27, VoiceCallSurface.tsx:23) |
| SV-139 | Shared | Session feed, handling, unsupervised and paused cards | ui/src/components/supervisorPanel/ChatFeedCards.tsx:65 | local UI | - | both | none found | phone-hidden (importers only WidePanel.tsx:11 (RA:9501) and desktop) |
| SV-140 | Desktop | Desktop supervisor workspace | ui/src/components/supervisorPanel/DesktopSupervisorWorkspace.tsx:1 | local UI | - | both | DesktopSupervisorWorkspace.test.tsx | desktop-only (imports desktop parts; no remote importer) |
| SV-141 | Desktop | Desktop panel host | ui/src/components/supervisorPanel/SupervisorPanelHost.tsx:1 | local UI | - | both | SupervisorPanelHost.test.tsx | desktop-only (no remote importer) |
| SV-142 | Desktop | Panel showcase | ui/src/components/supervisorPanel/SupervisorPanelShowcase.tsx:1 | local UI | - | both | none found | desktop-only (no importer) |
| SV-143 | Desktop | Holder adopt control | ui/src/components/supervisorPanel/HolderAdopt.tsx:1 | local UI | - | both | none found | desktop-only (only importer SupervisorPanelHost.tsx:40) |
| SV-144 | Desktop | Desktop secret request wrapper | ui/src/components/supervisorPanel/DesktopSecretRequest.tsx:11 | local UI | - | both | none found | desktop-only (no remote importer) |
| SV-145 | Desktop | Supervisor bot hosting screen | ui/src/components/supervisorBots/SupervisorBotHost.tsx:29 | local UI | - | both | SupervisorBotHost.test.tsx | desktop-only (imported by App.tsx, Sidebar.tsx) |
| SV-146 | Desktop | Supervisor terminal view | ui/src/components/supervisorChat/SupervisorTerminalView.tsx:1 | local UI | - | both | SupervisorTerminalView.test.tsx | desktop-only (App.tsx:170) |
| SV-147 | Desktop | Setup banner on desktop | ui/src/components/supervisor/DesktopSupervisorSetupBanner.tsx:7 | local UI | - | both | none found | desktop-only (App.tsx:122) |
| SV-148 | Desktop | Setup banner with steps and Not now | ui/src/components/supervisor/SupervisorSetupBanner.tsx:167 | local UI | - | both | SupervisorSetupBanner.test.tsx | desktop-only (importer DesktopSupervisorSetupBanner.tsx:7) |
| SV-149 | Desktop | Setup checklist | ui/src/components/supervisor/SetupChecklist.tsx:56 | local UI | - | both | SetupChecklist.test.tsx | desktop-only (SupervisorSetupBanner.tsx:10, onboarding/SupervisorStep.tsx:22) |

## Addendum
| ID | screen | behavior | component path:line | data source | states handled | platform | existing test | phone reachability |
|---|---|---|---|---|---|---|---|---|
| CH-174 | Chat | Thinking loader animation with rays appears after a delay | ui/src/remote/chat/ThinkingLoader.tsx:46 | session activity | delayed, thinking | both | none found | reachable (MobileChatComponents.tsx:50; RA:11386) |
| CH-175 | Chat | Leaving a thread records the last-seen watermark used for the New messages divider | ui/src/remote/chat/workspace/ThreadVisitWatermark.tsx:1 | local storage | - | both | none found | reachable (MobileChatWorkspace.tsx:51; RA:11386) |

## COVERAGE
| file | row ids |
|---|---|
| ui/src/components/supervisor/DesktopSupervisorSetupBanner.tsx | SV-147 SV-148  |
| ui/src/components/supervisor/PixelCallCanvas.tsx | VO-028  |
| ui/src/components/supervisor/ProjectMemorySwitches.tsx | SV-111  |
| ui/src/components/supervisor/SetupChecklist.tsx | SV-149  |
| ui/src/components/supervisor/SupervisorCallButton.tsx | VO-019  |
| ui/src/components/supervisor/SupervisorSetupBanner.tsx | SV-148  |
| ui/src/components/supervisor/VoiceCallSurface.tsx | VO-020 VO-021 VO-022 VO-023 VO-024 VO-025 VO-026 VO-027 VO-028 SV-138  |
| ui/src/components/supervisor/VoiceConversationButton.tsx | VO-012 VO-013 VO-014 VO-015 VO-016  |
| ui/src/components/supervisorBots/BotSwitcher.tsx | SV-077 SV-078 SV-079 SV-080 SV-081 SV-082 SV-138  |
| ui/src/components/supervisorBots/SupervisorBotHost.tsx | SV-145  |
| ui/src/components/supervisorChat/MemorySyncStatus.tsx | SV-067  |
| ui/src/components/supervisorChat/SupervisorChatSurface.tsx | SV-046 SV-047 SV-048 SV-049 SV-050 SV-051 SV-052 SV-053 SV-054 SV-055 SV-056  |
| ui/src/components/supervisorChat/SupervisorHistory.tsx | SV-057 SV-058 SV-059 SV-060 SV-061  |
| ui/src/components/supervisorChat/SupervisorModelPicker.tsx | SV-073 SV-074 SV-075 SV-076  |
| ui/src/components/supervisorChat/SupervisorTerminalView.tsx | SV-146  |
| ui/src/components/supervisorChat/SyncedMemoryDrawer.tsx | SV-062 SV-063 SV-064 SV-065 SV-066  |
| ui/src/components/supervisorPanel/ActionLog.tsx | SV-128  |
| ui/src/components/supervisorPanel/BacklogSection.tsx | SV-101 SV-102 SV-104  |
| ui/src/components/supervisorPanel/BlockerSummary.tsx | SV-127  |
| ui/src/components/supervisorPanel/ChatFeedCards.tsx | SV-139  |
| ui/src/components/supervisorPanel/Composer.tsx | SV-122  |
| ui/src/components/supervisorPanel/controls.tsx | SV-132  |
| ui/src/components/supervisorPanel/DecisionCard.tsx | SV-026 SV-027 SV-028 SV-029 SV-030 SV-031  |
| ui/src/components/supervisorPanel/DeliveriesSection.tsx | SV-105 SV-106 SV-107  |
| ui/src/components/supervisorPanel/DesktopSecretRequest.tsx | SV-144  |
| ui/src/components/supervisorPanel/DesktopSupervisorWorkspace.tsx | SV-140  |
| ui/src/components/supervisorPanel/HolderAdopt.tsx | SV-143  |
| ui/src/components/supervisorPanel/LeaseStatus.tsx | SV-130  |
| ui/src/components/supervisorPanel/LiveDecision.tsx | SV-025  |
| ui/src/components/supervisorPanel/OrchestrationPanel.tsx | SV-096 SV-097 SV-098 SV-100  |
| ui/src/components/supervisorPanel/orchestrationParts.tsx | SV-099  |
| ui/src/components/supervisorPanel/PanelSurface.tsx | SV-124 SV-127  |
| ui/src/components/supervisorPanel/PrSection.tsx | SV-093 SV-094 SV-095  |
| ui/src/components/supervisorPanel/ReportViewer.tsx | SV-091  |
| ui/src/components/supervisorPanel/Rows.tsx | SV-131  |
| ui/src/components/supervisorPanel/RulesLine.tsx | SV-126  |
| ui/src/components/supervisorPanel/SecretRequestCard.tsx | SV-033 SV-034 SV-035  |
| ui/src/components/supervisorPanel/SetupCard.tsx | SV-135  |
| ui/src/components/supervisorPanel/StatusGlyph.tsx | SV-134  |
| ui/src/components/supervisorPanel/StatusLine.tsx | SV-125  |
| ui/src/components/supervisorPanel/SupervisorAvatar.tsx | SV-137  |
| ui/src/components/supervisorPanel/SupervisorEvent.tsx | SV-133  |
| ui/src/components/supervisorPanel/SupervisorFrame.tsx | SV-136  |
| ui/src/components/supervisorPanel/SupervisorPanelHost.tsx | SV-141 SV-143  |
| ui/src/components/supervisorPanel/SupervisorPanelShowcase.tsx | SV-142  |
| ui/src/components/supervisorPanel/SupervisorReconnecting.tsx | SV-138  |
| ui/src/components/supervisorPanel/SupervisorRulesList.tsx | SV-108 SV-109 SV-110  |
| ui/src/components/supervisorPanel/SupervisorSidePanel.tsx | SV-069 SV-070 SV-071 SV-072  |
| ui/src/components/supervisorPanel/TranscriptSection.tsx | SV-090 SV-092  |
| ui/src/components/supervisorPanel/TwoStepConfirm.tsx | SV-103  |
| ui/src/remote/chat/ChatDensityContext.tsx | CH-158  |
| ui/src/remote/chat/ChatHostRefusalBanner.tsx | CH-079  |
| ui/src/remote/chat/chatMath.tsx | CH-061  |
| ui/src/remote/chat/ChatStartTray.tsx | CH-138  |
| ui/src/remote/chat/composer/ComposerContextRing.tsx | CH-124  |
| ui/src/remote/chat/composer/ComposerControlPill.tsx | CH-131  |
| ui/src/remote/chat/composer/ComposerPrimaryControls.tsx | CH-111 CH-112 CH-113 VO-011  |
| ui/src/remote/chat/composer/ComposerQueueTray.tsx | CH-095 CH-104 CH-105 CH-106 CH-115 CH-116 CH-117 CH-118 CH-119 CH-120 CH-121 CH-122  |
| ui/src/remote/chat/composer/ComposerSessionOptions.tsx | CH-127 CH-128  |
| ui/src/remote/chat/composer/ComposerSettingPills.tsx | CH-126 CH-129  |
| ui/src/remote/chat/composer/ComposerSuggestionMenus.tsx | CH-108 CH-110  |
| ui/src/remote/chat/DockedDecisionShelf.tsx | CH-153 CH-154 CH-155  |
| ui/src/remote/chat/messages/announcer.tsx | CH-074  |
| ui/src/remote/chat/messages/approvalMoreOptions.tsx | CH-145  |
| ui/src/remote/chat/messages/AssistantSelectionToolbar.tsx | CH-073  |
| ui/src/remote/chat/messages/ChatCodeBlock.tsx | CH-054 CH-055 CH-056  |
| ui/src/remote/chat/messages/codeHighlight.tsx | CH-053  |
| ui/src/remote/chat/messages/htmlRenderFrame.tsx | CH-080  |
| ui/src/remote/chat/messages/imageLightbox.tsx | CH-064 CH-065 CH-066 CH-067 CH-068 CH-069  |
| ui/src/remote/chat/messages/markdownLinks.tsx | CH-062 CH-063  |
| ui/src/remote/chat/messages/markdownTable.tsx | CH-057 CH-058  |
| ui/src/remote/chat/messages/mermaidBlock.tsx | CH-059 CH-060  |
| ui/src/remote/chat/messages/MessageActionsBar.tsx | CH-071 CH-072  |
| ui/src/remote/chat/messages/planCard.tsx | CH-051 CH-052  |
| ui/src/remote/chat/messages/threadFind.tsx | CH-075 CH-076 CH-077  |
| ui/src/remote/chat/MobileChatComponents.tsx | CH-022 CH-024 CH-029 CH-030 CH-031 CH-032 CH-033 CH-034 CH-035 CH-036 CH-037 CH-038 CH-039 CH-040 CH-041 CH-042 CH-049 CH-050 CH-144  |
| ui/src/remote/chat/MobileChatComposer.tsx | CH-082 CH-083 CH-093 CH-099 CH-103 CH-123 CH-125 CH-130  |
| ui/src/remote/chat/MobileChatMessage.tsx | CH-013 CH-020 CH-021 CH-023 CH-025 CH-026 CH-027 CH-028 CH-043 CH-047 CH-070  |
| ui/src/remote/chat/MobileChatWorkspace.tsx | CH-004 CH-005 CH-006 CH-007 CH-008 CH-009 CH-010 CH-011 CH-016 CH-017 CH-018 CH-019 CH-048 CH-141 CH-156 CH-157  |
| ui/src/remote/chat/MobileOverflowSheet.tsx | CH-168 CH-169 CH-170  |
| ui/src/remote/chat/MobileSessionSwitcherSheet.tsx | CH-166 CH-167  |
| ui/src/remote/chat/MobileSheet.tsx | CH-172  |
| ui/src/remote/chat/MobileTopBar.tsx | CH-159 CH-160 CH-161 CH-162 CH-163 CH-164 CH-165  |
| ui/src/remote/chat/ModelReasoningSheet.tsx | CH-132 CH-133 CH-134 CH-135  |
| ui/src/remote/chat/MultiTargetVoiceSheet.tsx | VO-005 VO-007 VO-008 VO-009 VO-010  |
| ui/src/remote/chat/promptAttach/ReferenceAnswerAttachments.tsx | CH-152  |
| ui/src/remote/chat/ReferencePromptCard.tsx | CH-143 CH-146 CH-147 CH-148 CH-149 CH-150 CH-151  |
| ui/src/remote/chat/referenceWorkGroup.tsx | CH-044 CH-045 CH-046  |
| ui/src/remote/chat/ThinkingLoader.tsx | CH-174  |
| ui/src/remote/chat/workspace/ThreadVisitWatermark.tsx | CH-175  |
| ui/src/remote/chat/workspace/TimelineMinimap.tsx | CH-078  |
| ui/src/remote/supervisorChat/PhoneChatPanel.tsx | SV-044 SV-045 SV-053 SV-055 SV-068  |
| ui/src/remote/supervisorPanel/leaseCards.tsx | SV-129  |
| ui/src/remote/supervisorPanel/leaseFeed.tsx | SV-010  |
| ui/src/remote/supervisorPanel/PhoneSupervisorHome.tsx | VO-019 SV-002 SV-003 SV-004 SV-005 SV-006 SV-007 SV-008 SV-011 SV-012 SV-013 SV-014 SV-015 SV-016 SV-017 SV-018 SV-019 SV-020 SV-021 SV-024 SV-032 SV-036 SV-043 SV-083 SV-084 SV-085 SV-086 SV-087 SV-088 SV-089 SV-120 SV-121  |
| ui/src/remote/supervisorPanel/PhoneSupervisorSettings.tsx | SV-112  |
| ui/src/remote/supervisorPanel/WidePanel.tsx | SV-123 SV-127 SV-139  |
