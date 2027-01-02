import { memo, useEffect, useState } from "react";
import { Image, StyleSheet, View } from "react-native";

import { strings } from "../../../../strings";
import { Icon, Menu, radius, space, Text, Touch, useTheme } from "../../../../ui";
import { useActions } from "../context";
import type { HostImage } from "../requests";
import type { ImageRef } from "../shared";

const HOLD_MS = 500;

export const Pictures = memo(function Pictures({ images }: { images: readonly ImageRef[] }) {
  return (
    <View style={styles.row}>
      {images.map((image) => (
        <Picture key={image.ref} image={image} />
      ))}
    </View>
  );
});

function Picture({ image }: { image: ImageRef }) {
  const { colors } = useTheme();
  const { loadImage, openPicture, sharePicture, copyPicture } = useActions();
  const [shown, setShown] = useState<HostImage | "failed" | null>(null);
  useEffect(() => {
    let gone = false;
    loadImage?.(image, false).then(
      (loaded) => !gone && setShown(loaded),
      () => !gone && setShown("failed"),
    );
    return () => {
      gone = true;
    };
  }, [image, loadImage]);
  const say = strings.chat.image;
  const frame = [styles.picture, { backgroundColor: colors.surface, borderColor: colors.border }];
  if (!loadImage || shown === "failed") {
    return (
      <View style={[frame, styles.note]}>
        <Icon name="image" color="textTertiary" />
        <Text variant="caption" color="textSecondary" style={styles.words}>{loadImage ? say.failed : say.unavailable}</Text>
      </View>
    );
  }
  const picture = { ref: image, preview: shown };
  return (
    <Menu
      onLongPress
      actions={[
        { label: say.open, icon: "fullscreen", onSelect: () => openPicture(picture) },
        { label: say.save, icon: "share", onSelect: () => sharePicture(picture) },
        { label: say.copy, icon: "copy", onSelect: () => copyPicture(picture) },
      ]}
    >
      {(open) => (
        <Touch testID={`image-${image.ref}`} accessibilityLabel={say.open} accessibilityHint={say.actions} delayLongPress={HOLD_MS} onLongPress={open ?? undefined} onPress={() => openPicture(picture)} style={frame}>
          {shown ? <Image source={{ uri: shown.uri }} resizeMode="cover" accessible={false} style={styles.image} /> : null}
        </Touch>
      )}
    </Menu>
  );
}

const styles = StyleSheet.create({
  row: { flexDirection: "row", flexWrap: "wrap", gap: space.s },
  picture: { width: 168, height: 126, borderRadius: radius.control, borderWidth: StyleSheet.hairlineWidth, overflow: "hidden" },
  image: { width: "100%", height: "100%" },
  note: { alignItems: "center", justifyContent: "center", gap: space.xs, padding: space.s },
  words: { textAlign: "center" },
});
