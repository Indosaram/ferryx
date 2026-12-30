import { forwardRef, useCallback, useEffect, useImperativeHandle, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { EditorContent, useEditor } from "@tiptap/react";
import StarterKit from "@tiptap/starter-kit";
import Link from "@tiptap/extension-link";
import Image from "@tiptap/extension-image";
import { mahoComposeMarkers } from "./mahoComposeMarkers";
import {
  Bold,
  ImagePlus,
  Italic,
  Strikethrough,
  Link as LinkIcon,
  List,
  ListOrdered,
  Quote,
  Redo,
  Undo,
  Check,
  X,
} from "lucide-react";
import type { MutableRefObject, ReactNode } from "react";
import { useToast } from "../ui/Toast";
import { Input } from "../ui/Input";
import { cn } from "../../lib/utils";
import { isMobile } from "../../utils/platform";

export type RichTextEditorFlushResult = { html: string; text: string } | null;

export const RICH_TEXT_DEBOUNCE_MS = 150;

export interface RichTextEditorHandle {
  flush: () => RichTextEditorFlushResult;
}

interface RichTextEditorProps {
  content: string;
  onChange: (html: string, text: string) => void;
  placeholder?: string;
  ariaLabel?: string;
  autoFocus?: boolean;
  /** Debounce delay (ms) for onChange HTML/text serialization. Defaults to 150ms; 0 emits synchronously. */
  debounceMs?: number;
  /** Optional ref populated with a synchronous flush() function for send/save/switch boundaries. */
  flushRef?: MutableRefObject<(() => RichTextEditorFlushResult) | null>;
  /** Optional lightweight dirty signal fired synchronously on the first buffered edit before debounce settles. */
  onPendingEdit?: () => void;
}

function ToolbarButton({
  onClick,
  active,
  children,
  title,
}: {
  onClick: () => void;
  active?: boolean;
  children: ReactNode;
  title: string;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      title={title}
      aria-label={title}
      aria-pressed={active}
      className={`mail-pressable flex h-8 w-8 items-center justify-center rounded-md pointer-coarse:h-11 pointer-coarse:w-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary ${
        active
          ? "bg-primary/10 text-primary"
          : "text-muted-foreground hover:bg-surface-hover hover:text-foreground"
      }`}
    >
      {children}
    </button>
  );
}

export const RichTextEditor = forwardRef<RichTextEditorHandle, RichTextEditorProps>(function RichTextEditor(
  {
    content,
    onChange,
    placeholder,
    ariaLabel,
    autoFocus,
    debounceMs = RICH_TEXT_DEBOUNCE_MS,
    flushRef,
    onPendingEdit,
  },
  ref,
) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const fileInputRef = useRef<HTMLInputElement>(null);
  const mobile = isMobile();
  const [showLinkInput, setShowLinkInput] = useState(false);
  const [linkValue, setLinkValue] = useState("");
  const lastEmittedHtmlRef = useRef<string | null>(content);
  const pendingTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hasPendingUpdateRef = useRef(false);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;
  const onPendingEditRef = useRef(onPendingEdit);
  onPendingEditRef.current = onPendingEdit;
  const debounceMsRef = useRef(debounceMs);
  debounceMsRef.current = debounceMs;
  const editorRef = useRef<ReturnType<typeof useEditor> | null>(null);

  const flushPending = useCallback((): RichTextEditorFlushResult => {
    if (pendingTimerRef.current !== null) {
      clearTimeout(pendingTimerRef.current);
      pendingTimerRef.current = null;
    }
    if (!hasPendingUpdateRef.current) return null;
    const currentEditor = editorRef.current;
    hasPendingUpdateRef.current = false;
    if (!currentEditor) return null;
    const html = currentEditor.getHTML();
    const text = currentEditor.getText();
    lastEmittedHtmlRef.current = html;
    onChangeRef.current(html, text);
    return { html, text };
  }, []);

  useImperativeHandle(ref, () => ({ flush: flushPending }), [flushPending]);

  useEffect(() => {
    if (!showLinkInput) return;
    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setShowLinkInput(false);
      }
    }
    document.addEventListener("keydown", handleKeyDown);
    return () => document.removeEventListener("keydown", handleKeyDown);
  }, [showLinkInput]);
  const editor = useEditor({
    extensions: [
      StarterKit,
      Link.configure({
        openOnClick: false,
        HTMLAttributes: { class: "text-primary underline" },
      }),
      Image.configure({
        inline: true,
        allowBase64: true,
      }),
      ...mahoComposeMarkers,
    ],
    content,
    onUpdate: (props) => {
      const activeEditor = props?.editor ?? editorRef.current;
      if (activeEditor) {
        editorRef.current = activeEditor;
      }
      const delay = debounceMsRef.current;
      if (delay <= 0) {
        if (pendingTimerRef.current !== null) {
          clearTimeout(pendingTimerRef.current);
          pendingTimerRef.current = null;
        }
        hasPendingUpdateRef.current = false;
        if (!activeEditor) return;
        const html = activeEditor.getHTML();
        const text = activeEditor.getText();
        lastEmittedHtmlRef.current = html;
        onChangeRef.current(html, text);
        return;
      }
      if (!hasPendingUpdateRef.current) {
        hasPendingUpdateRef.current = true;
        onPendingEditRef.current?.();
      }
      if (pendingTimerRef.current !== null) {
        clearTimeout(pendingTimerRef.current);
      }
      pendingTimerRef.current = setTimeout(() => {
        flushPending();
      }, delay);
    },
    onBlur: () => {
      flushPending();
    },
    editorProps: {
      attributes: {
        class:
          cn(
            "prose prose-invert prose-sm max-w-none focus:outline-none px-6 py-4 text-sm text-foreground",
            mobile ? "min-h-[200px]" : "min-h-[200px]",
          ),
        "data-placeholder": placeholder ?? "",
        "aria-label": ariaLabel ?? t("compose.richTextEditor"),
      },
    },
  });

  editorRef.current = editor;

  useEffect(() => {
    if (!flushRef) return;
    flushRef.current = flushPending;
    return () => {
      if (flushRef.current === flushPending) {
        flushRef.current = null;
      }
    };
  }, [flushRef, flushPending]);

  useEffect(() => {
    return () => {
      flushPending();
    };
  }, [flushPending]);

  useEffect(() => {
    if (!editor) return;
    // Fast path: skip the redundant editor.getHTML() serialization when `content`
    // matches the HTML we just emitted to the parent.
    if (content === lastEmittedHtmlRef.current) return;

    if (pendingTimerRef.current !== null) {
      clearTimeout(pendingTimerRef.current);
      pendingTimerRef.current = null;
    }
    hasPendingUpdateRef.current = false;

    const currentHtml = editor.getHTML();
    if (currentHtml !== content) {
      lastEmittedHtmlRef.current = content;
      editor.commands.setContent(content, { emitUpdate: false });
    } else {
      lastEmittedHtmlRef.current = currentHtml;
    }
  }, [content, editor]);

  useEffect(() => {
    if (autoFocus && editor) {
      editor.commands.focus("end");
    }
  }, [autoFocus, editor]);

  if (!editor) return null;

  const showStrike = !mobile;
  const showImage = true;
  const showBlockquote = !mobile;
  const showUndo = !mobile;
  const showRedo = !mobile;

  function handleLink() {
    const previousUrl = editor.getAttributes("link").href;
    setLinkValue(previousUrl ?? "");
    setShowLinkInput(true);
  }

  function applyLink() {
    const url = linkValue.trim();
    if (url === "") {
      editor.chain().focus().extendMarkRange("link").unsetLink().run();
      setShowLinkInput(false);
      return;
    }

    editor.chain().focus().extendMarkRange("link").setLink({ href: url }).run();
    setShowLinkInput(false);
  }

  function handleInsertImage() {
    fileInputRef.current?.click();
  }

  function handleFileChange(event: React.ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0];
    if (!file) return;

    const MAX_SIZE = 2 * 1024 * 1024; // 2MB
    if (file.size > MAX_SIZE) {
      toast("error", t("compose.imageTooLarge"));
      event.target.value = "";
      return;
    }

    const reader = new FileReader();
    reader.onload = (e) => {
      const dataUrl = e.target?.result as string;
      if (dataUrl) {
        // The file name is the alt text; a blocking prompt mid-compose is not.
        editor.chain().focus().setImage({ src: dataUrl, alt: file.name.replace(/\.[^.]+$/, "") }).run();
      }
    };
    reader.readAsDataURL(file);
    event.target.value = "";
  }

  return (
    <div className="flex flex-1 flex-col">
      <div className={cn("border-b border-border/60 px-1 py-1.5", mobile && "py-2")} role="toolbar" aria-label={t("compose.formattingOptions")}>
        <div className="flex flex-wrap items-center gap-0.5">
          <ToolbarButton
            onClick={() => editor.chain().focus().toggleBold().run()}
            active={editor.isActive("bold")}
            title={t("compose.bold")}
          >
            <Bold size={16} />
          </ToolbarButton>
          <ToolbarButton
            onClick={() => editor.chain().focus().toggleItalic().run()}
            active={editor.isActive("italic")}
            title={t("compose.italic")}
          >
            <Italic size={16} />
          </ToolbarButton>
          {showStrike && (
            <ToolbarButton
              onClick={() => editor.chain().focus().toggleStrike().run()}
              active={editor.isActive("strike")}
              title={t("compose.strikethrough")}
            >
              <Strikethrough size={16} />
            </ToolbarButton>
          )}

          {!mobile && <div className="mx-1 h-5 w-px bg-border" />}

          <ToolbarButton onClick={handleLink} active={editor.isActive("link")} title={t("compose.link")}>
            <LinkIcon size={16} />
          </ToolbarButton>
          {showImage && (
            <ToolbarButton onClick={handleInsertImage} title={t("compose.insertImage")}>
              <ImagePlus size={16} />
            </ToolbarButton>
          )}

          {!mobile && <div className="mx-1 h-5 w-px bg-border" />}

          <ToolbarButton
            onClick={() => editor.chain().focus().toggleBulletList().run()}
            active={editor.isActive("bulletList")}
            title={t("compose.bulletList")}
          >
            <List size={16} />
          </ToolbarButton>
          <ToolbarButton
            onClick={() => editor.chain().focus().toggleOrderedList().run()}
            active={editor.isActive("orderedList")}
            title={t("compose.orderedList")}
          >
            <ListOrdered size={16} />
          </ToolbarButton>
          {showBlockquote && (
            <ToolbarButton
              onClick={() => editor.chain().focus().toggleBlockquote().run()}
              active={editor.isActive("blockquote")}
              title={t("compose.blockquote")}
            >
              <Quote size={16} />
            </ToolbarButton>
          )}

          {!mobile && <div className="mx-1 h-5 w-px bg-border" />}

          {showUndo && (
            <ToolbarButton onClick={() => editor.chain().focus().undo().run()} title={t("compose.undo")}>
              <Undo size={16} />
            </ToolbarButton>
          )}
          {showRedo && (
            <ToolbarButton onClick={() => editor.chain().focus().redo().run()} title={t("compose.redo")}>
              <Redo size={16} />
            </ToolbarButton>
          )}
        </div>
        {showLinkInput && (
          <div
            className="mt-2 flex items-end gap-2 rounded-xl border border-border bg-card/40 p-2"
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
                setShowLinkInput(false);
              } else if (e.key === "Enter") {
                e.preventDefault();
                applyLink();
              }
            }}
          >
            <Input
              value={linkValue}
              onChange={setLinkValue}
              label={t("compose.urlPrompt")}
              placeholder="https://"
              autoFocus
              className={mobile ? "h-11" : "h-9"}
            />
            <button
              type="button"
              onClick={applyLink}
              className={`flex ${mobile ? "h-11 w-11" : "h-9 w-9"} items-center justify-center rounded-lg bg-primary text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2`}
              aria-label={t("common.save")}
            >
              <Check size={16} />
            </button>
            <button
              type="button"
              onClick={() => setShowLinkInput(false)}
              className={`mail-pressable flex ${mobile ? "h-11 w-11" : "h-9 w-9"} items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring`}
              aria-label={t("common.cancel", "Cancel")}
            >
              <X size={16} />
            </button>
          </div>
        )}
        <input
          ref={fileInputRef}
          type="file"
          accept="image/*"
          onChange={handleFileChange}
          className="hidden"
        />
      </div>

      <div className="flex-1 overflow-y-auto">
        <EditorContent editor={editor} />
      </div>
    </div>
  );
});
