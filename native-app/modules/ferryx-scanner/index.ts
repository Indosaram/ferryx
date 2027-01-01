// The QR scanner of Android's Play services. Its own screen holds the camera, so the app asks for no
// permission and carries neither a camera library nor a recognition model (2.5 MB per download).
import { requireNativeModule } from "expo";

/** The text of the code, or null when the person closed the scanner. Rejects where there is none. */
export const scanCode = (): Promise<string | null> => requireNativeModule<{ scan(): Promise<string | null> }>("FerryxScanner").scan();
