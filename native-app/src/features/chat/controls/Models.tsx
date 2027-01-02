import { useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { IconButton, Row, RowGroup, space, SwitchRow, Text, TextField } from "../../../ui";
import { useAccount, usePhoneData } from "../../account/AccountProvider";
import type { Model } from "./nextChat";

/** With fewer, everything is in sight. */
const SEARCH_FROM = 7;

type ModelsProps = { agent: string; models: readonly Model[]; current: string | null; /** What `null` stands for, where the agent may decide itself. */ none?: string; onPick: (id: string | null) => void };

/** The models of an agent. Favorites come first and are the same for every chat. */
export function Models({ agent, models, current, none, onPick }: ModelsProps) {
  const say = strings.chatWriting.controls;
  const { data } = useAccount();
  const stored = usePhoneData((phone) => JSON.stringify(phone.preference("favoriteModels")));
  const favorites = JSON.parse(stored) as readonly string[];
  const [search, setSearch] = useState("");
  const [onlyFavorites, setOnlyFavorites] = useState(false);
  const keyOf = ({ id }: Model) => `${agent}:${id}`;
  const isFavorite = (model: Model) => favorites.includes(keyOf(model));
  // Without a favorite there is no switch to turn it off with.
  const filtering = onlyFavorites && models.some(isFavorite);
  const words = search.trim().toLowerCase();
  const shown = models
    .filter((model) => (!filtering || isFavorite(model)) && `${model.label} ${model.id}`.toLowerCase().includes(words))
    .sort((a, b) => Number(isFavorite(b)) - Number(isFavorite(a)));
  const toggle = (model: Model) => {
    const key = keyOf(model);
    data.setPreference("favoriteModels", isFavorite(model) ? favorites.filter((other) => other !== key) : [...favorites, key]).catch(() => console.warn("The favorites could not be stored"));
  };
  return (
    <>
      {models.length >= SEARCH_FROM ? <TextField testID="search-models" label={say.search} value={search} onChangeText={setSearch} autoCapitalize="none" autoCorrect={false} /> : null}
      {models.some(isFavorite) ? <RowGroup><SwitchRow testID="only-favorites" title={say.favorites} on={onlyFavorites} onChange={setOnlyFavorites} /></RowGroup> : null}
      <RowGroup title={say.models}>
        {none !== undefined && words === "" && !filtering ? [<Row key="" testID="model:" title={none} selected={current === null} onPress={() => onPick(null)} />] : []}
        {shown.map((model) => (
          <View key={model.id} style={styles.model}>
            <View style={styles.row}><Row testID={`model:${model.id}`} title={model.label} detail={model.label === model.id ? undefined : model.id} selected={model.id === current} onPress={() => onPick(model.id)} /></View>
            <IconButton testID={`favorite:${model.id}`} icon="bookmark" label={isFavorite(model) ? say.unfavorite(model.label) : say.favorite(model.label)} color={isFavorite(model) ? "link" : "textTertiary"} onPress={() => toggle(model)} />
          </View>
        ))}
        {shown.length === 0 && models.length > 0 ? [<Text key="none" variant="secondary" color="textSecondary" style={styles.none}>{say.noModels}</Text>] : []}
      </RowGroup>
    </>
  );
}

const styles = StyleSheet.create({
  model: { flexDirection: "row", alignItems: "center" },
  row: { flex: 1 },
  none: { padding: space.l },
});
