import { ChevronDown, Plus } from "lucide-react";
import { useState } from "react";
import { supportedBrowserProfiles, useBrowserSettings } from "../../../lib/browserSettings";
import { SPACE_IDENTITY_ICONS, type BrowserStore } from "../../../state/browserStore";
import { ErrorNote } from "../../ui/ErrorNote";
import { MahoSpaceIdentity } from "./MahoSpaceIdentity";

export function MahoCreateSpace({ store, onDone }: { store: BrowserStore; onDone: () => void }) {
  const { settings } = useBrowserSettings();
  const [name, setName] = useState("");
  const [icon, setIcon] = useState<string>();
  const [profileId, setProfileId] = useState(settings.defaultProfileId);
  const [pickingIcon, setPickingIcon] = useState(false);
  const [error, setError] = useState<string | null>(null);
  return (
    <form className="maho-create-space-pane" role="dialog" aria-label="Create Space" data-maho-nonmodal="" onSubmit={(event) => {
      event.preventDefault();
      const result = store.createSpace({ name, icon, profileId });
      if (!result.ok) { setError("Couldn't create the Space. Enter a name and try again."); return; }
      store.setActiveSpace(result.value.id);
      onDone();
    }}>
      <div className="maho-create-space-pane__badge" aria-hidden="true">
        <MahoSpaceIdentity icon={icon} fallback="Globe" />
      </div>
      <h2>Create a Space</h2>
      <p>Separate your tabs for life, work, projects, and more.</p>
      <div className="maho-create-space-pane__name">
        <button type="button" aria-label="Choose space icon" aria-expanded={pickingIcon} onClick={() => setPickingIcon(!pickingIcon)}>{icon ? <MahoSpaceIdentity icon={icon} /> : <Plus />}</button>
        <input aria-label="Space name" placeholder="Space name" autoFocus value={name} onChange={(event) => setName(event.target.value)} />
      </div>
      {pickingIcon ? <div className="maho-create-space-pane__icons" role="group" aria-label="Space identity icon">
        <button type="button" aria-label="No icon" aria-pressed={!icon} onClick={() => { setIcon(undefined); setPickingIcon(false); }}>None</button>
        {SPACE_IDENTITY_ICONS.map((candidate) => <button type="button" key={candidate} aria-label={candidate} aria-pressed={icon === candidate} onClick={() => { setIcon(candidate); setPickingIcon(false); }}><MahoSpaceIdentity icon={candidate} /></button>)}
      </div> : null}
      <label className="maho-create-space-pane__profile">
        Profile
        <span className="maho-create-space-pane__select-wrap">
          <select aria-label="Choose profile" value={profileId} onChange={(event) => setProfileId(event.target.value)}>{supportedBrowserProfiles(settings).map((profile) => <option key={profile.id} value={profile.id}>{profile.name}</option>)}</select>
          <ChevronDown className="maho-create-space-pane__select-chevron" aria-hidden="true" />
        </span>
      </label>
      <div className="maho-create-space-pane__bottom">
        {error ? <ErrorNote error={error} /> : null}
        <button type="submit" disabled={!name.trim()}>Create</button>
        <button type="button" onClick={onDone}>Cancel</button>
      </div>
    </form>
  );
}
