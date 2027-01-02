import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useSyncExternalStore } from "react";

import { strings } from "../../../strings";
import { EmptyState, ErrorNote, Row, RowGroup, Screen, Sheet } from "../../../ui";
import { useAccount } from "../../account/AccountProvider";
import { useWorktrees } from "../../worktrees/WorktreesProvider";
import type { ChatSheetParams } from "../controls/screens";
import { useDesk } from "./desk";
import { removeSaved, savedDrafts } from "./saved";
import { storesOf } from "./stores";

/** Drafts put aside. One that is used goes into the message box and out of this list. */
export function SavedDraftsSheet({ navigation, route: { params } }: NativeStackScreenProps<ChatSheetParams, "SavedDrafts">) {
  const say = strings.chatWriting.saved;
  const { clock } = useWorktrees();
  const stores = storesOf(useAccount().data, clock);
  useSyncExternalStore(stores.subscribe, stores.version);
  const desk = useDesk(params.chat);
  const drafts = savedDrafts(stores);
  return (
    <Sheet title={say.title} onClose={navigation.goBack} scrolls>
      <Screen testID="saved-drafts">
        {desk ? null : <ErrorNote message={strings.chatWriting.controls.unavailable} />}
        {drafts.length === 0 ? <EmptyState title={say.none} message={say.noneDetail} /> : (
          <RowGroup>
            {drafts.map((draft) => (
              <Row
                key={draft.id}
                testID={`saved:${draft.id}`}
                icon="bookmark"
                title={draft.text}
                detail={draft.attachmentNames.length > 0 ? say.files(draft.attachmentNames.join(", ")) : undefined}
                disabled={!desk}
                onPress={() => {
                  // First into the message box: closed in between, it is in both and not in none.
                  desk?.insert(draft.text);
                  void removeSaved(stores, draft);
                  navigation.goBack();
                }}
                menu={[{ label: say.remove, icon: "delete", destructive: true, onSelect: () => void removeSaved(stores, draft) }]}
              />
            ))}
          </RowGroup>
        )}
      </Screen>
    </Sheet>
  );
}
