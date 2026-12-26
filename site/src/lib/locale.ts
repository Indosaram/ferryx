export type LocaleCode = 'en' | 'zh-cn';

export interface LandingLocale {
  code: LocaleCode;
  lang: 'en' | 'zh-CN';
  basePath: string;
  switchPath: string;
  labels: { skipPreview: string };
  copy: { previewTitle: string; previewDescription: string };
  nav: { release: string; features: string; docs: string; architecture: string; language: string; theme: string; discord: string; github: string };
  hero: { title: string; titleEnd: string; github: string; license: string; facts: string };
  film: { label: string; pause: string; play: string };
  scene: { pause: string; play: string };
  features: {
    persistence: { title: string; description: string; ask: string; running: string; result: string; working: string; workingClosed: string; finished: string; close: string; reopen: string; link: string };
    workbench: { title: string; description: string; panes: { chat: string; terminal: string; browser: string; desktop: string; mail: string }; points: ReadonlyArray<{ name: string; text: string }> };
    remote: { title: string; description: string; copy: string; copied: string; onServer: string; inFerryx: string; connected: string };
    supervisor: { title: string; description: string; ask: string; started: string; question: string; finished: string; options: ReadonlyArray<string> };
    mobile: {
      title: string;
      description: string;
      link: string;
      linkHref: string;
      points: ReadonlyArray<{ name: string; text: string }>;
      stage: {
        inboxBadge: string;
        syncedBadge: string;
        secondaryItem: string;
        userPrompt: string;
        approvalQuestion: string;
        approve: string;
        decline: string;
        liveActivity: string;
        voiceToggle: string;
        terminalToggle: string;
        statusWaiting: string;
        statusApproved: string;
        statusRunning: string;
      };
    };
  };
  agents: { title: string; description: string; anyCli: string; footnote: string };
  footer: { closing: string; tagline: string; features: string; architecture: string; useCases: string; compare: string; privacy: string; copyright: string };
  download: { platform: string; select: string; all: string; label: string; detected: string; allReleases: string };
}

const messages = {
  en: {
    lang: 'en',
    labels: { skipPreview: 'Skip past the live preview' },
    copy: {
      previewTitle: 'Try it yourself.',
      previewDescription: 'This is the app\u2019s own interface. Ask Claude Code for a change. On a larger screen, the left bar also opens the browser, remote desktop and mail. Answers and data are made up.',
    },
    nav: { release: 'Latest release', features: 'Features', docs: 'Docs', architecture: 'Architecture', language: '中文', theme: 'Switch theme', discord: 'Join the Ferryx Discord', github: 'Ferryx on GitHub' },
    hero: { title: 'One window', titleEnd: 'for your coding agents.', github: 'View on GitHub', license: 'macOS, Windows, and Linux · source-available under the', facts: 'product facts' },
    film: { label: 'Ferryx product film: one task from chat to browser, remote desktop, email and Slack', pause: 'Pause film', play: 'Play film' },
    scene: { pause: 'Pause animation', play: 'Play animation' },
    features: {
      persistence: {
        title: 'Quit the app halfway.\nCome back to finished work.',
        description: 'Your agents run in the background, not inside the window. Quit or update Ferryx and they carry on, then open it again to see what they did. Shutting down the computer still stops them.',
        ask: 'Run all the tests and fix what fails.', running: 'Running tests', result: 'All 48 tests pass. I fixed one failing price check.',
        working: 'Claude Code is running tests', workingClosed: 'Ferryx is closed. Claude Code is still running tests', finished: 'Claude Code finished',
        close: 'Quit Ferryx', reopen: 'Open Ferryx',
        link: 'Session survival, measured per release',
      },
      workbench: {
        title: 'Browser, remote desktop\nand email included.',
        description: 'Ask in chat, see the result in the browser, try it on another computer and answer the email about it. You never leave Ferryx.',
        panes: { chat: 'Claude Code', terminal: 'Terminal', browser: 'Browser', desktop: 'Remote desktop', mail: 'Email' },
        points: [
          { name: 'Chat or terminal', text: 'Talk to the agent in chat, or switch the same session to its real terminal.' },
          { name: 'Browser', text: 'Open the page your agent just built. Approve it, and the agent can read and click through the page too.' },
          { name: 'Remote desktop', text: 'See and control a paired Mac, Windows or Linux machine in a pane, over the same relay.' },
          { name: 'Email', text: 'Gmail, Outlook or IMAP. Agents skip the accounts you keep private, and anything they send waits first, so you can cancel it.' },
        ],
      },
      remote: {
        title: 'Add a server with one command.',
        description: 'Run it on a Linux server, a VPS or a Mac. The machine shows up in Ferryx with its projects, and you work on them as if they were local. No SSH setup, no open ports.',
        copy: 'Copy install command', copied: 'Copied', onServer: 'Run this on the server', inFerryx: 'It appears in Ferryx', connected: 'Connected',
      },
      supervisor: {
        title: 'Away from your desk? Use Slack.',
        description: 'Give an agent a task and answer its questions from a channel. The work happens on your own machine, in Ferryx. Discord works too.',
        ask: 'Add a yearly toggle to the pricing page and run the tests.', started: 'Claude Code is working on it.', question: 'Claude Code asks: run bun test?', finished: 'Claude Code finished. All 48 tests pass.', options: ['Yes', 'No'],
      },
      mobile: {
        title: 'Control your agents\nfrom your phone.',
        description: 'A Tauri v2 companion for iOS and Android that connects to your desktop relay. Triage approvals, review agent chats, or drop into a terminal from anywhere. Build from source (com.ferryx.mobile); App Store and Google Play releases are pending.',
        link: 'Build from source on GitHub',
        linkHref: 'https://github.com/Indosaram/ferryx/blob/main/mobile/README.md',
        points: [
          { name: 'Supervisor queue & approvals', text: 'Triage waiting sessions in one feed and approve or decline agent prompts with a tap.' },
          { name: 'Chat, voice & terminal', text: 'Work in MobileChatWorkspace with voice input, attachments, and a DOM terminal fallback.' },
          { name: 'iOS native integrations', text: 'Track progress in Live Activities, use CarPlay voice conversations, and receive encrypted push alerts.' },
          { name: 'Android native integrations', text: 'Stay updated with FCM push and Live Updates, backed by haptic feedback and biometric unlock.' },
        ],
        stage: {
          inboxBadge: '2 waiting',
          syncedBadge: 'Synced',
          secondaryItem: 'Apply migration 014_sessions.sql?',
          userPrompt: 'Add yearly pricing toggle and run tests.',
          approvalQuestion: 'Run bun test before pushing?',
          approve: 'Approve',
          decline: 'Decline',
          liveActivity: 'Claude Code · Running tests',
          voiceToggle: 'Voice',
          terminalToggle: 'Terminal',
          statusWaiting: 'Waiting for approval',
          statusApproved: 'Approved · running',
          statusRunning: 'All 48 tests passed',
        },
      },
    },
    agents: {
      title: 'Runs the agents you already use.',
      description: 'Any command that runs in a terminal runs in a pane \u2014 Claude Code, Codex, Antigravity (agy), or anything else you can type.',
      anyCli: '+ any CLI',
      footnote: 'Status detection ships for the {count} agents above and reads each pane as working, waiting on you, or idle. It drives the pane status indicator, desktop notifications, and the Dock attention badge on macOS.',
    },
    footer: { closing: 'Leave it running.', tagline: 'A native terminal for coding agents', features: 'Features', architecture: 'Architecture Docs', useCases: 'Use Cases', compare: 'Compare', privacy: 'Privacy Policy', copyright: 'Ferryx Contributors. All rights reserved.' },
    download: { platform: 'Select platform', select: 'Select platform and architecture', all: 'All Platforms', label: 'Download Ferryx', detected: 'Detected', allReleases: 'All releases on GitHub' },
  },
  'zh-cn': {
    lang: 'zh-CN',
    labels: { skipPreview: '跳过实时预览' },
    copy: {
      previewTitle: '亲自试试。',
      previewDescription: '这是应用本身的界面（英文）。向 Claude Code 提出修改试试。在较大的屏幕上，还可以从左侧栏打开浏览器、远程桌面和邮件。此处的回答和数据均为虚构。',
    },
    nav: { release: '最新版本', features: '功能', docs: '文档（英文）', architecture: '架构', language: 'English', theme: '切换主题', discord: '加入 Ferryx Discord', github: '在 GitHub 上查看 Ferryx' },
    hero: { title: '所有编码智能体，', titleEnd: '都在一个窗口里。', github: '在 GitHub 上查看', license: 'macOS、Windows 和 Linux · 源代码可用，采用', facts: '产品事实（英文）' },
    film: { label: 'Ferryx 产品影片：一项任务，从聊天到浏览器、远程桌面、邮件和 Slack', pause: '暂停影片', play: '播放影片' },
    scene: { pause: '暂停动画', play: '播放动画' },
    features: {
      persistence: {
        title: '中途退出应用，\n回来时工作已完成。',
        description: '智能体在后台运行，而不是在窗口里。退出或更新 Ferryx，它们会继续工作，重新打开就能看到结果。关闭电脑仍会让它们停止。',
        ask: '运行全部测试，修复失败的部分。', running: '正在运行测试', result: '48 项测试全部通过。我修复了一处价格校验。',
        working: 'Claude Code 正在运行测试', workingClosed: 'Ferryx 已关闭，Claude Code 仍在运行测试', finished: 'Claude Code 已完成',
        close: '退出 Ferryx', reopen: '打开 Ferryx',
        link: '每个版本的会话存活实测（英文）',
      },
      workbench: {
        title: '浏览器、远程桌面\n和邮件，都已内置。',
        description: '在聊天中提出需求，在浏览器中查看结果，在另一台电脑上试用，再回复相关邮件，全程无需离开 Ferryx。',
        panes: { chat: 'Claude Code', terminal: '终端', browser: '浏览器', desktop: '远程桌面', mail: '邮件' },
        points: [
          { name: '聊天或终端', text: '在聊天中与智能体对话，也可以把同一会话切换到真实的终端。' },
          { name: '浏览器', text: '打开智能体刚做好的页面。经你批准后，智能体也能读取并点击页面。' },
          { name: '远程桌面', text: '通过同一个中继，在窗格中查看并控制已配对的 Mac、Windows 或 Linux 机器。' },
          { name: '邮件', text: '支持 Gmail、Outlook 和 IMAP。智能体会跳过你设为私密的账户，它发出的邮件会先等待，你可以随时取消。' },
        ],
      },
      remote: {
        title: '一行命令，添加一台服务器。',
        description: '在 Linux 服务器、VPS 或 Mac 上运行它，这台机器和它的项目就会出现在 Ferryx 中，用起来和本地项目一样。无需配置 SSH，也无需开放端口。',
        copy: '复制安装命令', copied: '已复制', onServer: '在服务器上运行', inFerryx: '随即出现在 Ferryx 中', connected: '已连接',
      },
      supervisor: {
        title: '不在电脑前？用 Slack。',
        description: '在频道里给智能体派任务、回答它的提问。工作仍在你自己机器上的 Ferryx 中进行。也支持 Discord。',
        ask: '给定价页加上按年付费的切换，并运行测试。', started: 'Claude Code 正在处理。', question: 'Claude Code 询问：运行 bun test 吗？', finished: 'Claude Code 已完成，48 项测试全部通过。', options: ['是', '否'],
      },
      mobile: {
        title: '用手机随时掌控\n你的编码智能体。',
        description: '面向 iOS 与 Android 的 Tauri v2 伴侣应用，通过你的桌面中继连接。随时处理审批、查看智能体对话或切入终端。当前需从源码构建（com.ferryx.mobile），App Store 与 Google Play 尚待上架。',
        link: '在 GitHub 查看源码构建指南（英文）',
        linkHref: 'https://github.com/Indosaram/ferryx/blob/main/mobile/README.md',
        points: [
          { name: '督导队列与交互审批', text: '在一个队列中集中处理等待确认的会话，轻点即可批准或拒绝智能体请求。' },
          { name: '聊天、语音与终端', text: '在 MobileChatWorkspace 中支持语音输入、附件发送，并可随时切换至 DOM 终端回退视图。' },
          { name: 'iOS 原生集成', text: '支持实时活动（Live Activities）、CarPlay 语音交互以及端到端加密推送通知。' },
          { name: 'Android 原生集成', text: '支持 FCM 推送与实时更新通知（Live Updates），并内置触觉反馈和生物识别解锁。' },
        ],
        stage: {
          inboxBadge: '2 项待确认',
          syncedBadge: '已同步',
          secondaryItem: '应用迁移 014_sessions.sql 吗？',
          userPrompt: '加上按年付费切换并运行测试。',
          approvalQuestion: '推送前先运行 bun test 吗？',
          approve: '批准',
          decline: '拒绝',
          liveActivity: 'Claude Code · 正在运行测试',
          voiceToggle: '语音',
          terminalToggle: '终端',
          statusWaiting: '等待审批',
          statusApproved: '已批准 · 运行中',
          statusRunning: '48 项测试全部通过',
        },
      },
    },
    agents: {
      title: '适配你已经在用的编码智能体',
      description: '凡是能在终端里运行的命令都能在窗格中运行——Claude Code、Codex、Antigravity (agy)，或你输入的任意命令。',
      anyCli: '+ 任意 CLI',
      footnote: '内置状态检测覆盖以上 {count} 个智能体，可识别每个窗格处于运行中、等待输入或空闲状态，并驱动窗格状态指示、桌面通知以及 macOS 程序坞提醒角标。',
    },
    footer: { closing: '让它继续跑。', tagline: '为编码智能体打造的原生终端', features: '功能', architecture: '架构文档（英文）', useCases: '使用场景（英文）', compare: '对比（英文）', privacy: '隐私政策（英文）', copyright: 'Ferryx 贡献者。保留所有权利。' },
    download: { platform: '选择平台', select: '选择平台和架构', all: '所有平台', label: '下载 Ferryx', detected: '已检测', allReleases: '在 GitHub 查看所有版本' },
  },
} as const;

export function getLocale(code: LocaleCode, baseUrl: string): LandingLocale {
  const locale = messages[code];
  const base = baseUrl.endsWith('/') ? baseUrl : `${baseUrl}/`;
  return {
    code,
    lang: locale.lang,
    basePath: code === 'en' ? base : `${base}zh-cn/`,
    switchPath: code === 'en' ? `${base}zh-cn/` : base,
    labels: locale.labels,
    copy: locale.copy,
    nav: locale.nav,
    hero: locale.hero,
    film: locale.film,
    scene: locale.scene,
    features: locale.features,
    agents: locale.agents,
    footer: locale.footer,
    download: locale.download,
  };
}
