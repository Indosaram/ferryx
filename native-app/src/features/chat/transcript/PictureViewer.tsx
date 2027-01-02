import { useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../../strings";
import { ErrorNote, IconButton, Loading, space } from "../../../ui";
import { ViewerPage, type ViewerPageHandle } from "../../files/ViewerPage";
import { type Picture, useActions } from "./context";
import { Overlay } from "./Overlay";
import type { HostImage } from "./requests";

const say = strings.chat.image;

/** A picture over the whole screen, in the page that also shows picture files. It is small until its original arrived. */
export function PictureViewer({ picture, onClose }: { picture: Picture; onClose: () => void }) {
  const { loadImage, sharePicture, copyPicture } = useActions();
  const { bottom } = useSafeAreaInsets();
  const page = useRef<ViewerPageHandle>(null);
  const [image, setImage] = useState<HostImage | null>(picture.preview);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    // The computer is away; the picture comes when it is back.
    if (!loadImage) return setFailed(picture.preview === null);
    let gone = false;
    setFailed(false);
    loadImage(picture.ref, true).then(
      (original) => !gone && setImage(original),
      () => !gone && setFailed(true),
    );
    return () => {
      gone = true;
    };
  }, [picture, loadImage]);
  const document = useMemo(() => image && ({ kind: "image", source: { base64: image.base64, mediaType: image.mediaType }, name: say.title } as const), [image]);
  const files = strings.files;
  return (
    <Overlay full testID="picture-viewer" title={say.title} onClose={onClose}>
      {document ? <ViewerPage ref={page} document={document} origin={null} onEvent={(event) => event.on === "failed" && setFailed(true)} /> : failed ? null : <Loading label={files.preparing} />}
      {failed ? <ErrorNote message={say.failed} /> : null}
      <View style={[styles.bar, { paddingBottom: bottom }]}>
        <IconButton icon="zoomOut" label={files.zoomOut} onPress={() => page.current?.run({ do: "zoom", to: "out" })} />
        <IconButton icon="fit" label={files.fit} onPress={() => page.current?.run({ do: "zoom", to: "fit" })} />
        <IconButton icon="zoomIn" label={files.zoomIn} onPress={() => page.current?.run({ do: "zoom", to: "in" })} />
        <IconButton testID="picture-share" icon="share" label={say.save} onPress={() => sharePicture({ ...picture, preview: image })} />
        <IconButton testID="picture-copy" icon="copy" label={say.copy} onPress={() => copyPicture({ ...picture, preview: image })} />
      </View>
    </Overlay>
  );
}

const styles = StyleSheet.create({ bar: { flexDirection: "row", justifyContent: "space-evenly", paddingTop: space.xs } });
