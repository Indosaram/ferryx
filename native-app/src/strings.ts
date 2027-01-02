import type { MigrationChoice } from "../modules/ferryx-migration/src/migrate";
import type { StartNotice } from "./start/startPhone";

const ATTACH_KEY_DATABASE = "idb:ferryx.account/";
/** The databases of the previous app, as its user knows them. */
const PARTS: Readonly<Record<string, string>> = {
  [ATTACH_KEY_DATABASE]: "the key your computers know this phone by",
  "idb:ferryx.themeBackgrounds/": "theme pictures",
};

function lostParts({ missing, pictures }: { missing: string[]; pictures: string[] }): string {
  const named = missing.map((part) => PARTS[part] ?? "some data");
  if (pictures.length > 0) named.push(`the theme picture${pictures.length > 1 ? "s" : ""} ${pictures.join(", ")}`);
  return named.join(" and ");
}

const notices: Readonly<Record<StartNotice, string>> = {
  signInAgain:
    "Ferryx was rebuilt, and your sign-in could not be carried over. Sign in again to get your computers back. Mail on this phone is still here.",
  oldDataUnread: "Your data from the previous version of Ferryx could not be read in full.",
  newerVersion: "A newer version of Ferryx was used on this phone. Update Ferryx to go on. Nothing was changed.",
  locked: "Your saved sign-in is locked. Unlock the phone, then open Ferryx again.",
  storageFailed: "Ferryx could not read its saved data. Free up some space, then try again.",
  background: "Open Ferryx to finish the update.",
  noAnswer: "Getting your Ferryx data ready takes longer than it should. Wait a little longer with Try again, or close Ferryx and open it again.",
};

/** The button for a choice and what is lost by pressing it. */
function choice(way: MigrationChoice): { label: string; loses: string } {
  const lost = "missing" in way ? lostParts(way) : "";
  const pairing = "missing" in way && way.missing.includes(ATTACH_KEY_DATABASE) ? " You have to pair your computers again." : "";
  switch (way.kind) {
    case "copy":
      return {
        label: `Continue with the copy from ${way.savedAt.toLocaleString()}`,
        loses: "Later changes are lost. Messages that were waiting come back as drafts.",
      };
    case "without":
      return { label: `Continue without ${lost}`, loses: `Everything else is kept.${pairing}` };
    case "older":
      return {
        label: "Continue with the older data on this phone",
        loses:
          "Later changes are lost, and you may have to sign in again. Messages that were waiting come back as drafts." +
          (lost ? ` Also missing: ${lost}.${pairing}` : ""),
      };
    case "fresh":
      return { label: "Sign in fresh", loses: "Drafts, settings and paired computers of this phone are lost. Mail stays." };
  }
}

/** What the app says to people, in one place. Screens take their sentences from here. */
export const strings = {
  connectionsUnavailable: (reason: string) => `Connections are unavailable in this app. (${reason})`,
  /** Taking over the previous app's data, see modules/ferryx-migration. */
  migration: {
    notices,
    retry: "Try again",
    cancel: "Cancel",
    choice,
    loading: "Getting your Ferryx data ready",
    machineKeysPending: "Some security keys of your computers could not be saved yet. Ferryx tries again the next time it opens.",
    keyMissing: "The key your computers know this phone by could not be read or saved, so Ferryx does not connect yet. It keeps trying while it is open.",
  },
  connection: {
    signedOut: "Your session expired. Sign in again to reach your computers. Unsent messages are still here.",
    phoneKeyUnread: "The security keys on this phone could not be read, so Ferryx can't connect. It keeps trying; unlocking the phone or restarting it can help.",
    unreachable: (name: string) => `${name} can't be reached right now. Ferryx keeps trying.`,
    computerOffline: (name: string) => `${name} is offline. Ferryx connects again by itself when it is back.`,
    phoneOffline: (name: string) => `This phone is offline. Ferryx connects to ${name} again by itself when the network is back.`,
    reconnecting: (name: string) => `Reconnecting to ${name}`,
    slow: "Still connecting... your computer may be asleep.",
    sessionExpired: (name: string) => `Your session expired. Sign in again to reconnect to ${name}.`,
    otherAccount: (name: string) => `${name} does not accept this account. Sign in with the account it belongs to.`,
    keyChanged: (name: string) => `${name}'s security key changed. Sign in again to pair this phone with it.`,
    notLinked: (name: string) => `${name} is no longer linked to this account.`,
    phoneUnknown: (name: string) => `${name} no longer knows this phone. Sign in again to pair it.`,
    pairingUnsupported: "This computer was added in a way that no longer works, so this phone can't connect to it. Sign in to your Ferryx account to add it again.",
    pairAgainConfirm: "Signing in again removes this phone's current pairing. You'll pick your computer again after you sign in.",
    updateComputer: (name: string) => `Update Ferryx on ${name} to connect from this phone.`,
    noDirectRoute: (name: string) => `No direct route to ${name} answered. Ferryx stays off the relay until you choose it.`,
    planLimit: (name: string) => `Your plan does not include remote access to ${name} right now.`,
    signInAgain: "Sign in again",
    tryAgain: "Try again",
    retryDirect: "Retry direct",
    useRelay: "Use relay",
    cancel: "Cancel",
    chooseRoute: "Choose how to connect",
    noRoute: "Not connected",
    route: { relay: "Relay, encrypted", lan: "Local network", tailscale: "Tailscale", webrtc: "Direct" },
    transport: { auto: "Automatic", relay: "Relay", direct: "Direct only" },
  },
  account: {
    title: "Account",
    open: "Account",
    signIn: {
      title: "Sign in to Ferryx",
      intro: "Your computers and their agents, from this phone. Ferryx emails you a link, so there is no password.",
      email: "Email address",
      placeholder: "name@example.com",
      send: "Email me a sign-in link",
      pairedComputers: "Paired computers",
      pairedDetail: (count: number) => (count === 1 ? "1 computer works without an account" : `${count} computers work without an account`),
      waitingTitle: "Check your email",
      waiting: (email: string) =>
        `We sent a sign-in link to ${email}. Open it on any device and confirm it in the browser, then come back: Ferryx signs in by itself. Check spam if it doesn't arrive.`,
      expiresIn: (time: string) => `Link expires in ${time}`,
      trouble: "Having trouble reaching Ferryx. Still trying...",
      resend: "Send a new link",
      resendIn: (seconds: number) => `Send a new link in ${seconds} s`,
      otherEmail: "Use a different email",
      errors: {
        badEmail: "That doesn't look like an email address. Check it and try again.",
        tooMany: "Too many sign-in links were requested. Wait a while, then try again.",
        mailFailed: "The email could not be sent. Try again in a moment.",
        unreachable: "Couldn't reach Ferryx. Check your connection and try again.",
        sendFailed: "Couldn't send the sign-in link. Try again in a moment.",
        used: "This sign-in link was already used. Send a new one.",
        expired: "This sign-in link expired. Send a new one.",
        usedOrExpired: "This sign-in link was already used or expired. Send a new one.",
        invalid: "This sign-in request is no longer valid. Send a new link.",
        notSaved: "Your sign-in could not be saved on this phone. Free up some space, then send a new link.",
      },
    },
    signedInAs: "Signed in as",
    noEmail: "Signed in",
    theme: "Theme",
    themeMode: { system: "Automatic", light: "Light", dark: "Dark" },
    phoneAlerts: "Phone alerts",
    addMail: "Add mail account",
    buildInfo: "Build information",
    signOut: "Sign out",
    signOutQuestion: "Sign out of Ferryx?",
    signOutDetail: "Unsent messages and drafts on this phone are removed. Your computers keep running.",
    signOutFailed: "You are still signed in",
    signOutFailedDetail: "This phone could not remove the account's data. Free up some space, then sign out again.",
    cancel: "Cancel",
    remove: {
      open: "Delete account",
      title: "Delete your account?",
      detail: "Your account, its list of computers and everything synced with it are deleted for good. Nothing on your computers is removed.",
      email: "Type your account's email to confirm",
      confirm: "Delete account",
      errors: {
        mismatch: "That email does not match this account. Type the email you signed in with.",
        subscription: "This account still has an active subscription. Cancel it first, then delete the account.",
        expired: "Your sign-in expired. Sign in again, then retry.",
        unreachable: "Couldn't reach Ferryx. Your account was not changed as far as this phone knows. Try again.",
        failed: "Couldn't delete the account. Try again in a moment.",
        notRemovedHere: "Your account was deleted, but this phone could not remove its data. Free up some space, then press the button again.",
      },
    },
    plan: {
      reached: "Plan limit reached",
      suspended: "Remote access suspended",
      names: { free: "Free", pro_monthly: "Pro (monthly)", pro_annual: "Pro (annual)", team_monthly: "Team (monthly)", team_annual: "Team (annual)" } as Readonly<
        Record<string, string>
      >,
      current: "current",
      suspendedDetail: (plan: string | undefined) =>
        `Remote access is stopped for this account${plan ? ` on the ${plan} plan` : ""}. Your computers and their sessions are untouched; only the account connection is stopped.`,
      reachedDetail: (plan: string | undefined) => `This account reached the computer limit included with ${plan ? `the ${plan}` : "its"} plan.`,
      usage: (used: number, limit: number) => `${used} of ${limit} computers in use`,
      limit: (limit: number) => `${limit} computers included`,
      used: (used: number) => `${used} computers in use`,
      graceEnds: (date: string) => `Grace period ends ${date}`,
      graceEnded: (date: string) => `Grace period ended ${date}`,
      stopped: (date: string) => `Remote access stopped ${date}`,
      soon: "Paid plans with more computers are coming soon.",
      pricing: "See pricing",
      retry: "Check again",
    },
  },
  machines: {
    title: "Computers",
    paired: "Paired computers",
    signIn: "Sign in to your account",
    loading: "Loading your computers",
    slow: "Loading your computers takes longer than expected.",
    failed: "Your computers could not be loaded.",
    retry: "Retry",
    details: "View connection details",
    add: "Add a computer",
    none: "No computers yet",
    noneDetail: "Open Ferryx on a computer and sign in with the same account, or add one with the code it shows.",
    nonePaired: "No paired computers",
    nonePairedDetail: "Sign in to your account to reach the computers that belong to it.",
    phoneOffline: "This phone is offline. Ferryx reaches your computers again by itself when the network is back.",
    allOffline: "All your computers are offline. Open Ferryx on one of them to reach it from here.",
    joining: "Waiting for it to connect",
    status: {
      online: "Online",
      offline: "Offline",
      connecting: "Connecting",
      failed: "Can't connect",
      unpaired: "Not paired",
      unknown: "Pairing unknown",
    },
    lastSeen: (when: string) => `Last seen ${when}`,
    milliseconds: (ms: number) => `${ms} ms`,
    agents: (running: number, waiting: number) =>
      [running > 0 ? `${running} running` : "", waiting > 0 ? `${waiting} waiting for you` : ""].filter(Boolean).join(", "),
    lastUsed: "Last used",
    remove: "Remove pairing",
    removeQuestion: (name: string) => `Remove ${name}?`,
    removeDetail: "This phone forgets the computer and can't reach it until it is paired again. Nothing on the computer changes.",
    cancel: "Cancel",
    gone: "This computer is no longer on this phone.",
    agentsTitle: "Agents",
    noAgents: "No agents are running.",
    runningCount: "Running",
    waitingCount: "Waiting for you",
    tools: "Resources and agent accounts",
    update: { title: "Update Ferryx", detail: (name: string) => `${name} and this phone run versions of Ferryx that don't understand each other. Update Ferryx on both.`, check: "Check again" },
    pairAgain: "Pair again",
    connection: {
      title: "Connection details",
      network: "Phone network",
      connected: "Connected",
      noNetwork: "No network",
      service: "Account service",
      account: "Account",
      signedOut: "Signed out",
      phoneKey: "This phone's key",
      keyReady: "Ready",
      keyMissing: "Not readable yet",
      computer: "Computer",
      state: "State",
      path: "Path",
      latency: "Latency",
      system: "System",
      addresses: "Known addresses",
      directPath: "Direct connection",
      directPathDetail: "Connects to your computers without the relay when the network allows it.",
      unknown: "Not known",
    },
    addComputer: {
      title: "Add a computer",
      intro: "On the computer, run ferryx-cli up. It shows a link, a code like ABCD-EFGH and, in newer versions, a QR code.",
      scan: "Scan a QR code",
      code: "Code",
      placeholder: "ABCD-EFGH",
      find: "Continue",
      desktop: "Computers with the Ferryx app are added when you sign in there with this account.",
      found: "Add this computer?",
      detail: "Approve it only if you started this and the code on the computer is the same.",
      name: "Name",
      system: "System",
      address: "Asked from",
      approve: "Add computer",
      deny: "It wasn't me",
      errors: {
        code: "Enter the 8 letters and digits that the computer shows.",
        notFerryx: "That is not a code of a Ferryx computer.",
        otherServer: "That code belongs to another Ferryx service than the one you are signed in to.",
        notFound: "No computer waits with this code. Check it, or start again on the computer.",
        expired: "This code expired. Start again on the computer.",
        decided: "This code was already answered.",
        foreign: "This computer asked for another account. Sign in with the email it was started with.",
        claimed: "This computer already belongs to another account.",
        unreachable: "Couldn't reach Ferryx. Check your connection and try again.",
        failed: "The computer could not be added. Try again in a moment.",
      },
    },
    scanner: {
      title: "Scan a QR code",
      hint: "Point the camera at the QR code that ferryx-cli up shows. An older version shows only the code to enter.",
      typeInstead: "Enter the code instead",
      unavailable: "The scanner did not open. Enter the code instead.",
      blocked: "Ferryx can't use the camera. Allow it in the phone's settings, or enter the code instead.",
      settings: "Open settings",
    },
    resources: {
      title: "Resources",
      loading: "Reading the computer",
      processor: "Processor",
      memory: "Memory",
      disk: "Free disk space",
      uptime: "Running for",
      cores: (cores: number) => (cores === 1 ? "1 core" : `${cores} cores`),
      of: (part: string, whole: string) => `${part} of ${whole}`,
      unsupported: "This computer cannot report its resources yet. Update Ferryx on it.",
      refused: "This computer does not let this phone read its resources.",
      failed: "The resources could not be read.",
      accounts: "Agent accounts",
      accountsFooter: "A switched-off account is not used for new agents on this computer.",
      noAccounts: "No agent accounts are set up on this computer.",
      accountsFailed: "The agent accounts could not be read.",
      toggleFailed: (name: string) => `${name} could not be switched.`,
    },
  },
  lastSession: {
    loading: "Finding your last session...",
    "machine-unknown": "Your last session's computer is no longer on this account. Choose a session.",
    "machine-offline": "Your last session's computer is offline. Open Ferryx on it or choose another session.",
    "grant-missing": "Access to your last session's computer is unavailable. Reconnect it or choose another session.",
    "session-gone": "Your last session is no longer running. Choose a session; no replacement was started.",
    "inventory-incomplete": "Still checking your last session. It will open as soon as this computer finishes listing its sessions.",
    "worktree-gone": "Your last session's worktree is no longer available. Choose a session.",
    "network-error": "Couldn't resolve your last session. Check the connection or choose a session.",
    newerElsewhere: "Another device selected a newer session. Choose a session to continue here.",
    notSaved: "Your other devices could not be told about this session.",
  },
};
