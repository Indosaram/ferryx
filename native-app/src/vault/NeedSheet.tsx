import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../strings";
import { Button, EmptyState, ErrorNote, haptic, RowGroup, Screen, Sheet, space, Text, TextField } from "../ui";
import { Choice } from "./Choice";
import { draftFromForm, formFromNeed, isComplete, type ItemForm, sendingIsHalf, type Source } from "./form";
import type { VaultParams } from "./screens";
import { type Vault, useVault } from "./VaultProvider";
import { purposeText, requesterOf, titleOf, vaultError } from "./words";
import { type Approval, ITEM_KINDS, type NamedItem, type Need } from "./wire";

const say = strings.vault.need;
const NEW = "";
const SOURCES: readonly Source[] = ["builtin", "onepassword", "bitwarden"];
/** A secret is typed as it is, and no keyboard learns it. */
const PLAIN = { autoCapitalize: "none", autoCorrect: false, spellCheck: false, autoComplete: "off", textContentType: "none" } as const;

/** Gives the vault a secret that an agent needs: an item it has already, or a new one. */
export function NeedSheet({ navigation, route }: NativeStackScreenProps<VaultParams, "VaultNeed">) {
  const vault = useVault(route.params.machine);
  const waiting = vault?.listing?.approvals.find(({ id }) => id === route.params.approval);
  // What is typed stays when the connection drops, or when the request ends meanwhile.
  const [approval, setApproval] = useState(waiting);
  if (waiting && !approval) setApproval(waiting);
  const [keptVault, setKeptVault] = useState(vault);
  if (vault && vault !== keptVault) setKeptVault(vault);
  const activeVault = vault ?? keptVault;
  return (
    <Sheet title={say.title} scrolls onClose={navigation.goBack}>
      {activeVault && approval?.kind.kind === "need" ? (
        <NeedForm vault={activeVault} approval={approval} need={approval.kind} done={navigation.goBack} />
      ) : (
        <EmptyState title={say.gone} />
      )}
    </Sheet>
  );
}

/** A menu tells its entries apart by their text. */
function itemOptions(items: readonly NamedItem[]) {
  const twice = (title: string) => items.filter((item) => item.title === title).length > 1;
  return [
    { value: NEW, label: say.newItem },
    ...items.map(({ id, title }) => ({ value: id, label: say.existing(twice(title) ? `${title} (${id.slice(0, 8)})` : title) })),
  ];
}

function NeedForm({ vault, approval, need, done }: { vault: Vault; approval: Approval; need: Need; done: () => void }) {
  const [form, setForm] = useState<ItemForm>(() => formFromNeed(need));
  const [existing, setExisting] = useState(NEW);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const working = useRef(false);
  const items = vault.listing?.items ?? [];
  const set = (change: Partial<ItemForm>) => setForm((before) => ({ ...before, ...change }));

  const save = async () => {
    if (working.current) return;
    working.current = true;
    setBusy(true);
    setError(null);
    try {
      await vault.approvals.fulfill(approval, existing === NEW ? { item: draftFromForm(form) } : { itemId: existing });
      haptic("success");
      done();
    } catch (failure) {
      haptic("error");
      setError(vaultError(failure, say.failed));
      working.current = false;
      setBusy(false);
    } finally {
      set({ secret: "" });
    }
  };

  return (
    <Screen testID="vault-need">
      <View style={styles.body}>
        <View style={styles.words}>
          <Text variant="headline">{titleOf(approval, items, requesterOf(approval.principal, vault.listing?.machines ?? {}))}</Text>
          <Text variant="secondary" color="textSecondary">
            {purposeText(approval)}
          </Text>
          {need.reason ? <Text variant="secondary">{strings.vault.reason(need.reason)}</Text> : null}
        </View>
        {items.length > 0 ? (
          <View>
            <RowGroup>
              <Choice
                testID="vault-need-existing"
                label={say.use}
                value={existing}
                options={itemOptions(items)}
                onChange={(next) => {
                  setExisting(next);
                  if (next !== NEW) set({ secret: "" });
                }}
              />
            </RowGroup>
          </View>
        ) : null}
        {existing === NEW ? (
          <>
            <TextField testID="vault-need-title" label={say.name} value={form.title} disabled={busy} onChangeText={(title) => set({ title })} />
            <View>
              <RowGroup>
                <Choice testID="vault-need-kind" label={say.kind} value={form.kind} options={ITEM_KINDS.map((value) => ({ value, label: say.kinds[value] }))} onChange={(kind) => set({ kind })} />
                <Choice testID="vault-need-source" label={say.source} value={form.source} options={SOURCES.map((value) => ({ value, label: say.sources[value] }))} onChange={(source) => set({ source, secret: "" })} />
              </RowGroup>
            </View>
            {form.kind === "login" ? <TextField {...PLAIN} testID="vault-need-username" label={say.username} value={form.username} disabled={busy} onChangeText={(username) => set({ username })} /> : null}
            {form.source === "builtin" ? (
              // A hidden field is one line, and the lines of a key or a note matter.
              <TextField {...PLAIN} testID="vault-need-value" label={say.value} value={form.secret} disabled={busy} code {...(form.kind === "ssh_key" || form.kind === "note" ? { multiline: true } : { secureTextEntry: true })} onChangeText={(secret) => set({ secret })} />
            ) : (
              <TextField {...PLAIN} testID="vault-need-reference" label={say.reference[form.source]} code value={form.reference} disabled={busy} placeholder={form.source === "onepassword" ? "op://Private/Stripe/credential" : undefined} onChangeText={(reference) => set({ reference })} />
            )}
            {form.source === "bitwarden" ? <TextField {...PLAIN} testID="vault-need-field" label={say.field} help={say.fieldHelp} value={form.referenceField} disabled={busy} onChangeText={(referenceField) => set({ referenceField })} /> : null}
            <TextField {...PLAIN} testID="vault-need-origin" label={say.site} keyboardType="url" placeholder="https://example.com" value={form.origin} disabled={busy} onChangeText={(origin) => set({ origin })} />
            <TextField testID="vault-need-tags" label={say.tags} placeholder="cloud-host, billing" autoCapitalize="none" value={form.tags} disabled={busy} onChangeText={(tags) => set({ tags })} />
            <TextField {...PLAIN} testID="vault-need-hosts" label={say.hosts} placeholder="api.stripe.com" value={form.hosts} disabled={busy} onChangeText={(hosts) => set({ hosts })} />
            <TextField {...PLAIN} testID="vault-need-header" label={say.header} placeholder="Authorization" value={form.header} disabled={busy} error={sendingIsHalf(form) ? say.half : undefined} onChangeText={(header) => set({ header })} />
            <TextField {...PLAIN} testID="vault-need-prefix" label={say.prefix} placeholder="Bearer " value={form.prefix} disabled={busy} onChangeText={(prefix) => set({ prefix })} />
          </>
        ) : null}
        {error ? <ErrorNote message={error} /> : null}
        <View style={styles.words}>
          <Button testID="vault-need-save" kind="primary" wide label={existing === NEW ? say.save : say.useIt} busy={busy} disabled={busy || (existing === NEW && !isComplete(form))} onPress={() => void save()} />
          <Text variant="caption" color="textSecondary">
            {strings.vault.presence}
          </Text>
        </View>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.l },
  words: { paddingHorizontal: space.l, gap: space.s },
});
