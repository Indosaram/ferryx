import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState } from "react";
import { BackHandler, StyleSheet, View } from "react-native";

import { ConnectionStrip } from "../../connection/ConnectionStrip";
import { strings } from "../../strings";
import { EmptyState, type HeaderAction, headerActions, Loading, space, Text } from "../../ui";
import { useNotice } from "../preview/useNotice";
import type { Failure } from "./failures";
import { DownloadProgress, FileFailure, LargeFile } from "./FileProblems";
import { FindBar } from "./FindBar";
import type { Opened } from "./load";
import type { PageCommand, PageEvent } from "./protocol";
import type { FilesParams } from "./screens";
import { StrangerPage } from "./StrangerPage";
import { useDownload } from "./useDownload";
import { type FileState, useFile } from "./useFile";
import { answerPage, copyText } from "./useViewerEvents";
import { ViewerBar } from "./ViewerBar";
import { viewerMenu } from "./viewerMenu";
import { ViewerPage, type ViewerPageHandle } from "./ViewerPage";
import { canFind, initialViewer, shownDocument, viewerReducer } from "./viewerState";

type Props = NativeStackScreenProps<FilesParams, "FileViewer">;
const say = strings.files;
const nameOf = (path: string) => path.split(/[\\/]/).pop() || path;

/** A file of a computer, read only. Opened from a link in chat or in a terminal, and from file lists. */
export function FileViewerScreen({ route, navigation }: Props) {
  const { params } = route;
  const file = useFile(params);
  const [notify, notice] = useNotice();
  const download = useDownload(file.computer.send, notify);
  const { view } = file;
  const path = view.kind === "opened" ? view.file.path : params.path;
  useLayoutEffect(() => navigation.setOptions({ title: nameOf(path) }), [navigation, path]);

  const { start } = download;
  const openIn = useCallback(() => {
    if (view.kind === "opened") start(view.file);
  }, [view, start]);

  const body = () => {
    switch (view.kind) {
      case "loading":
        return (
          <>
            <Loading label={say.loading(nameOf(path))} />
            {view.percent !== null ? (
              <Text testID="file-progress" variant="secondary" color="textSecondary" style={styles.percent}>
                {say.loadingPercent(view.percent)}
              </Text>
            ) : null}
          </>
        );
      case "empty":
        return <EmptyState title={say.empty} />;
      case "large":
        return <LargeFile size={view.stream.size} percent={download.percent} failed={download.failed} onDownload={() => download.start(view.stream)} onCancel={download.cancel} />;
      case "failed":
        return <FileFailure failure={view.failure} onRetry={file.reload} />;
      case "opened":
        return <OpenFile key={view.file.path} opened={view.file} file={file} notify={notify} openIn={openIn} navigation={navigation} params={params} />;
    }
  };
  return (
    <View testID="file-viewer" style={styles.screen}>
      <ConnectionStrip link={file.computer.link} target={params.computer} onSignIn={navigation.popToTop} />
      <Text testID="file-path" variant="mono" color="textSecondary" selectable style={styles.path}>
        {say.path(path, params.line ?? null)}
      </Text>
      {body()}
      {view.kind === "opened" && download.percent !== null ? <DownloadProgress percent={download.percent} onCancel={download.cancel} /> : null}
      {notice}
    </View>
  );
}

type OpenFileProps = {
  opened: Opened;
  file: FileState;
  notify: (message: string) => void;
  openIn: () => void;
  navigation: Props["navigation"];
  params: FilesParams["FileViewer"];
};

function OpenFile({ opened, file, notify, openIn, navigation, params }: OpenFileProps) {
  const [state, act] = useReducer(viewerReducer, initialViewer);
  const [failure, setFailure] = useState<Failure | null>(null);
  const page = useRef<ViewerPageHandle>(null);
  const reading = useRef(new AbortController());
  const name = nameOf(opened.path);
  const shown = useMemo(() => shownDocument(opened.document, name, state.source), [opened.document, name, state.source]);
  const run = useCallback((command: PageCommand) => page.current?.run(command), []);
  const { computer, place, jump } = params;

  useEffect(() => {
    const abort = new AbortController();
    reading.current = abort;
    return () => abort.abort();
  }, []);
  useEffect(() => {
    if (jump) run(jump.to);
  }, [jump, run]);
  // A picture shown alone closes before the viewer does.
  useEffect(() => {
    if (!state.overlay) return;
    const back = BackHandler.addEventListener("hardwareBackPress", () => {
      run({ do: "closeOverlay" });
      return true;
    });
    return () => back.remove();
  }, [state.overlay, run]);

  const onEvent = (event: PageEvent) => {
    act({ type: "page", event });
    if (event.on === "cell") navigation.navigate("FileCell", { value: event.value, row: event.row, column: event.column });
    const ports = {
      path: opened.path,
      run,
      readAsset: file.readAsset,
      signal: () => reading.current.signal,
      openFile: (path: string, line?: number) => navigation.push("FileViewer", { computer, place, path, line }),
      notify,
      fail: setFailure,
    };
    answerPage(ports, event).catch((error: unknown) => {
      console.warn("the viewer could not answer its page", error);
      notify(say.failed);
    });
  };

  const find = canFind(shown);
  useLayoutEffect(() => {
    const menu = viewerMenu({
      document: opened.document,
      shown,
      state,
      act,
      run,
      copyPath: () => void copyText(opened.path, say.pathCopied, notify),
      copyText: (text) => void copyText(text, say.copied, notify),
      openIn,
      reload: file.reload,
      showOutline: () => navigation.navigate("FileOutline", { headings: [...state.headings] }),
    });
    const actions: HeaderAction[] = [{ icon: "more", label: say.more, menu }];
    if (find) actions.unshift({ icon: "search", label: say.find, onPress: () => act({ type: "finding", on: true }) });
    navigation.setOptions(headerActions(actions));
  }, [navigation, opened, shown, state, find, run, notify, openIn, file.reload]);

  if (failure) return <FileFailure failure={failure} onRetry={file.reload} />;
  const stranger = shown.kind === "html";
  return (
    <>
      {state.finding ? (
        <FindBar
          found={state.found}
          onFind={(query, step) => run({ do: "find", query, step })}
          onClose={() => {
            run({ do: "find", query: "", step: 0 });
            act({ type: "finding", on: false });
          }}
        />
      ) : null}
      {stranger ? <Sandboxed skipped={state.html?.skipped.length ?? 0} /> : null}
      {stranger && state.html ? <StrangerPage html={state.html.html} /> : null}
      {stranger && !state.html ? <Loading label={say.preparing} /> : null}
      {/* For HTML this page only puts the document together, unseen. */}
      {stranger && state.html ? null : (
        <View style={stranger ? styles.unseen : styles.page} pointerEvents={stranger ? "none" : "auto"}>
          <ViewerPage ref={page} document={shown} origin={opened.origin} onEvent={onEvent} />
        </View>
      )}
      <ViewerBar document={shown} state={state} act={act} run={run} onPickPage={() => state.pages && navigation.navigate("FilePage", state.pages)} />
    </>
  );
}

function Sandboxed({ skipped }: { skipped: number }) {
  return (
    <View testID="sandboxed" accessible accessibilityHint={say.sandboxHelp} style={styles.badge}>
      <Text variant="caption" color="textSecondary">
        {skipped > 0 ? `${say.sandboxed}. ${say.skipped(skipped)}` : say.sandboxed}
      </Text>
    </View>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  page: { flex: 1 },
  unseen: { position: "absolute", width: 1, height: 1, opacity: 0 },
  path: { paddingHorizontal: space.l, paddingVertical: space.s },
  percent: { textAlign: "center", paddingBottom: space.xxl },
  badge: { paddingHorizontal: space.l, paddingBottom: space.s },
});
