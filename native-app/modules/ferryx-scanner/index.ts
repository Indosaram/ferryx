// The QR scanner of Android's Play services. Its own screen holds the camera, so the app asks for no
// permission and carries neither a camera library nor a recognition model (2.5 MB per download).
import { requireNativeModule } from "expo";

const scanner = () => requireNativeModule<{ prepare(): Promise<void>; scan(): Promise<string | null> }>("FerryxScanner");

/** Play services may have to download the scanner first, which takes up to half a minute. Rejects where that fails. */
export const prepareScanner = (): Promise<void> => scanner().prepare();

/** The text of the code, or null when the person closed the scanner. Rejects where there is none, with the code
 * SCANNER_DOWNLOADING while Play services still fetch it. */
export const scanCode = (): Promise<string | null> => scanner().scan();
