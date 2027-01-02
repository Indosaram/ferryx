import { useIsFocused } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useLayoutEffect } from "react";

import { useWide } from "../../ui";
import type { WorktreeParams } from "./screens";
import type { SessionContents } from "./sessionContent";
import { SessionPane } from "./SessionPane";
import type { LayoutWriter } from "./sharedLayout";

type Props = NativeStackScreenProps<WorktreeParams, "Session"> & { contents?: SessionContents; layout?: LayoutWriter };

/** One session on a screen of its own. In a wide window home shows it beside the list instead. */
export function SessionScreen({ navigation, route: { params }, contents, layout }: Props) {
  const wide = useWide();
  const focused = useIsFocused();
  useLayoutEffect(() => {
    // A sheet above it is finished first.
    if (wide && focused) navigation.popTo("Home", { session: params });
  }, [navigation, wide, focused, params]);
  return <SessionPane target={params} contents={contents} layout={layout} header="native" onTarget={navigation.setParams} onLeave={navigation.goBack} />;
}
