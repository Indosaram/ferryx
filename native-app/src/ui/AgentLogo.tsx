import { Image, type ImageSourcePropType, StyleSheet } from "react-native";

import { ADAPTIVE_MONOCHROME_LOGOS, canonicalAgentType } from "../../../ui/src/lib/agentNames";
import { Icon } from "./Icon";
import { useTheme } from "./theme/ThemeProvider";

const OMO: ImageSourcePropType = require("./agents/omo.png");
/** Drawn from ui/src/assets/agent-logos; the notices for them are in its ATTRIBUTION.md. */
const LOGOS: Readonly<Record<string, ImageSourcePropType>> = {
  aider: require("./agents/aider.png"),
  antigravity: require("./agents/antigravity.png"),
  claude: require("./agents/claude.png"),
  cline: require("./agents/cline.png"),
  codex: require("./agents/codex.png"),
  copilot: require("./agents/copilot.png"),
  crush: require("./agents/crush.png"),
  cursor: require("./agents/cursor.png"),
  droid: require("./agents/droid.png"),
  gjc: require("./agents/gjc.png"),
  grok: require("./agents/grok.png"),
  kimi: require("./agents/kimi.png"),
  maho: OMO,
  omo: OMO,
  opencode: require("./agents/opencode.png"),
  pi: require("./agents/pi.png"),
};

/** The mark of an agent; a terminal sign for one that has none. The name stands next to it. */
export function AgentLogo({ agent }: { agent: string | null }) {
  const { colors } = useTheme();
  const name = canonicalAgentType(agent);
  const logo = name === null ? undefined : LOGOS[name];
  if (!logo || name === null) return <Icon name="terminal" color="textSecondary" />;
  return <Image source={logo} style={styles.logo} tintColor={ADAPTIVE_MONOCHROME_LOGOS.has(name) ? colors.text : undefined} accessible={false} />;
}

const styles = StyleSheet.create({ logo: { width: 24, height: 24, resizeMode: "contain" } });
