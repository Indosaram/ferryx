import { act, fireEvent, render, screen } from "@testing-library/react-native";
import type { ReactNode } from "react";
import { Text, TextInput } from "react-native";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import type {
  MailSignature,
  RichTextEditorSurfaceProps,
  SignaturesScreenProps,
} from "../composeTypes";
import { SignaturesScreen } from "../SignaturesScreen";

const storage = createMemoryThemeStorage();
const wrapper = ({ children }: { children: ReactNode }) => (
  <SafeAreaProvider initialMetrics={initialWindowMetrics}>
    <ThemeProvider storage={storage}>{children}</ThemeProvider>
  </SafeAreaProvider>
);

function TestEditorSurface({ testID, initialHtml, onHtmlChange }: RichTextEditorSurfaceProps) {
  return <TextInput testID={testID} defaultValue={initialHtml} onChangeText={onHtmlChange} />;
}

function TestHtmlPreview({ testID, html }: { readonly testID?: string; readonly html: string }) {
  return <Text testID={testID}>{html}</Text>;
}

function createSignature(id: string, name: string): MailSignature {
  return {
    id,
    account_id: null,
    name,
    body_html: `<p>${name}</p>`,
    body_text: name,
    is_default: false,
  } as unknown as MailSignature;
}

describe("SignaturesScreen synchronous double-tap guards", () => {
  it("prevents duplicate upsertSignature calls when Save is pressed twice before state commits", async () => {
    let resolveUpsert: ((value: { readonly ok: boolean }) => void) | null = null;
    const upsertSignature = jest.fn(
      () =>
        new Promise<{ readonly ok: boolean }>((resolve) => {
          resolveUpsert = resolve;
        }),
    );

    const api: SignaturesScreenProps["api"] = {
      listSignatures: jest.fn(async () => ({ ok: true, signatures: [] })),
      upsertSignature,
      deleteSignature: jest.fn(async () => ({ ok: true })),
    };

    await render(
      <SignaturesScreen
        isOffline={false}
        api={api}
        sanitizeEmailHtml={(html) => html}
        htmlToPlainText={(html) => html.replace(/<[^>]+>/g, "")}
        confirmDelete={jest.fn(async () => false)}
        EditorSurface={TestEditorSurface}
        HtmlPreview={TestHtmlPreview}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper },
    );

    await fireEvent.press(screen.getByTestId("add-signature-button"));
    await fireEvent.changeText(screen.getByTestId("signature-name-input"), "Work");
    await fireEvent.changeText(screen.getByTestId("rich-text-surface"), "<p>Regards</p>");

    const saveButton = screen.getByTestId("signature-save-button");
    const onPress = saveButton.props.onPress as (() => void) | undefined;
    expect(typeof onPress).toBe("function");

    await act(async () => {
      onPress?.();
      onPress?.();
    });

    expect(upsertSignature).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveUpsert?.({ ok: true });
    });
  });

  it("prevents duplicate confirmDelete calls when Delete is pressed twice before state commits", async () => {
    let resolveConfirm: ((confirmed: boolean) => void) | null = null;
    const confirmDelete = jest.fn(
      () =>
        new Promise<boolean>((resolve) => {
          resolveConfirm = resolve;
        }),
    );

    const sig = createSignature("sig-1", "Personal");
    const api: SignaturesScreenProps["api"] = {
      listSignatures: jest.fn(async () => ({ ok: true, signatures: [sig] })),
      upsertSignature: jest.fn(async () => ({ ok: true })),
      deleteSignature: jest.fn(async () => ({ ok: true })),
    };

    await render(
      <SignaturesScreen
        isOffline={false}
        api={api}
        sanitizeEmailHtml={(html) => html}
        htmlToPlainText={(html) => html.replace(/<[^>]+>/g, "")}
        confirmDelete={confirmDelete}
        EditorSurface={TestEditorSurface}
        HtmlPreview={TestHtmlPreview}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper },
    );

    const deleteButton = screen.getByTestId("delete-signature-sig-1");
    const onPress = deleteButton.props.onPress as (() => void) | undefined;
    expect(typeof onPress).toBe("function");

    await act(async () => {
      onPress?.();
      onPress?.();
    });

    expect(confirmDelete).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveConfirm?.(false);
    });
  });
});
