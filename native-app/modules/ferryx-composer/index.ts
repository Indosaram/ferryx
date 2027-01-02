// What a message box needs of the phone: the system's own pickers for photos, files and a new picture,
// and the keys of a real keyboard. The pickers ask for no permission to the photo library or storage.
import { requireNativeModule } from "expo";

export type PickSource = "photos" | "files" | "camera";
/** A copy in the app's cache. */
export type Picked = { readonly uri: string; readonly name: string; readonly type: string; readonly size: number };
/** One press on a real keyboard. Keys of the keyboard on the screen never come here. */
export type KeyPress = { readonly key: string; readonly command: boolean; readonly shift: boolean; readonly alt: boolean };

type Native = { pick(source: PickSource): Promise<Picked[]>; addListener(event: "onKey", listener: (press: KeyPress) => void): { remove(): void } };

let native: Native | null = null;
const module = () => (native ??= requireNativeModule<Native>("FerryxComposer"));

/** Nothing when the person closed the picker. Rejects with CAMERA_UNAVAILABLE where there is no camera. */
export const pick = (source: PickSource): Promise<Picked[]> => module().pick(source);

export function onKey(listener: (press: KeyPress) => void): () => void {
  const subscription = module().addListener("onKey", listener);
  return () => subscription.remove();
}
