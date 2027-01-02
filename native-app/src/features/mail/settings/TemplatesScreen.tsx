import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { EmptyState, ErrorNote, headerActions, Loading, type MenuAction, Row, RowGroup, Screen, space } from "../../../ui";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { initialBodyText } from "./SignatureScreen";
import { signatureWords as say } from "./words/signatures";

type Props = NativeStackScreenProps<MailParams, "MailTemplates">;

function detailOf(template: Wire.EmailTemplate): string | undefined {
  if (template.subject.trim()) return template.subject.trim();
  const line = initialBodyText(template).replace(/\s+/g, " ").trim();
  return line || undefined;
}

export function TemplatesScreen({ navigation }: Props) {
  const { source } = useMailStore();
  const notices = useNotices();
  const [items, setItems] = useState<readonly Wire.EmailTemplate[] | null>(null);
  const [failed, setFailed] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);
  const mounted = useRef(true);
  const readSeq = useRef(0);
  const loaded = useRef(false);
  const busyRef = useRef(false);

  const read = useCallback(async () => {
    const seq = ++readSeq.current;
    try {
      const list = await source.call("ListTemplates");
      if (!mounted.current || seq !== readSeq.current) return;
      loaded.current = true;
      setItems(list);
      setFailed(false);
    } catch (error) {
      if (!mounted.current || seq !== readSeq.current) return;
      console.warn("[mail] the templates were not read", mailError(error).code);
      setFailed(true);
    }
  }, [source]);

  useEffect(() => {
    mounted.current = true;
    void read();
    return () => {
      mounted.current = false;
    };
  }, [read]);

  useEffect(
    () =>
      navigation.addListener("focus", () => {
        if (loaded.current) void read();
      }),
    [navigation, read],
  );

  useLayoutEffect(() => {
    navigation.setOptions({
      title: say.templates.title,
      ...headerActions([{ icon: "add", label: say.templates.add, onPress: () => navigation.navigate("MailTemplate") }]),
    });
  }, [navigation]);

  async function remove(template: Wire.EmailTemplate) {
    if (busyRef.current || !items) return;
    busyRef.current = true;
    setBusyId(template.id);
    const previous = items;
    setItems(previous.filter((item) => item.id !== template.id));
    try {
      await source.call("DeleteTemplate", template.id);
      if (mounted.current) {
        notices.say(say.templates.deleted);
        void read();
      }
    } catch (error) {
      console.warn("[mail] the template was not deleted", mailError(error).code);
      if (mounted.current) {
        setItems(previous);
        notices.fail(say.templates.deleteFailed);
      }
    } finally {
      busyRef.current = false;
      if (mounted.current) setBusyId(null);
    }
  }

  function confirmDelete(template: Wire.EmailTemplate) {
    if (busyRef.current) return;
    Alert.alert(say.templates.deleteTitle(template.name), say.cannotUndo, [
      { text: say.cancel, style: "cancel" },
      { text: say.delete, style: "destructive", onPress: () => void remove(template) },
    ]);
  }

  function menuOf(template: Wire.EmailTemplate): MenuAction[] {
    return [
      { label: say.edit, icon: "edit", onSelect: () => navigation.navigate("MailTemplate", { template }) },
      { label: say.delete, icon: "delete", destructive: true, onSelect: () => confirmDelete(template) },
    ];
  }

  if (!items) {
    return failed ? (
      <EmptyState title={say.templates.loadFailed} action={{ label: say.retry, onPress: () => void read() }} />
    ) : (
      <Loading label={say.templates.loading} />
    );
  }

  if (items.length === 0) {
    return (
      <EmptyState
        title={say.templates.emptyTitle}
        message={say.templates.emptyMessage}
        action={{ label: say.templates.add, onPress: () => navigation.navigate("MailTemplate") }}
      />
    );
  }

  return (
    <Screen testID="mail-templates">
      <View style={styles.list}>
        {failed ? <ErrorNote message={say.templates.loadFailed} action={{ label: say.retry, onPress: () => void read() }} /> : null}
        <RowGroup>
          {items.map((template) => (
            <Row
              key={template.id}
              testID={`template-${template.id}`}
              title={template.name}
              detail={detailOf(template)}
              opens
              disabled={busyId === template.id}
              onPress={() => navigation.navigate("MailTemplate", { template })}
              menu={menuOf(template)}
            />
          ))}
        </RowGroup>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({ list: { gap: space.l } });
