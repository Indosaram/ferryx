import { useState } from "react";
import { Plus, Trash2 } from "lucide-react";

import {
  createTerminalProfile,
  deleteTerminalProfile,
  formatProfileEnv,
  normalizeProfileFolder,
  parseProfileEnv,
  setActiveTerminalProfile,
  updateTerminalProfile,
  useTerminalProfiles,
  type TerminalProfile,
  type TerminalProfileColors,
  type TerminalProfilePatch,
} from "../../lib/terminalProfiles";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { SettingField, SettingsGroup } from "./primitives";
import { ThemeColorField } from "./ThemeColorPicker";

const COLOR_FIELDS: readonly { key: keyof TerminalProfileColors; label: string }[] = [
  { key: "background", label: "Background" },
  { key: "foreground", label: "Text" },
  { key: "cursor", label: "Cursor" },
  { key: "selectionBackground", label: "Selection" },
];

/** Picks, creates and edits terminal profiles. Font and shell are edited in the group below it. */
export function TerminalProfilesGroup() {
  const { profiles, activeProfile } = useTerminalProfiles();
  const [error, setError] = useState<PlainError | null>(null);

  const change = (action: () => void) => {
    setError(null);
    try {
      action();
    } catch (err) {
      setError(plainError(err, "Couldn't save the profile."));
    }
  };

  return (
    <SettingsGroup
      title="Profile"
      action={
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => change(() => void createTerminalProfile({ name: "New profile" }))}
          className="no-drag h-7 shrink-0 gap-1.5 px-2 text-[13px] text-muted-foreground hover:bg-accent hover:text-foreground"
        >
          <Plus className="size-3" aria-hidden="true" />
          New profile
        </Button>
      }
    >
      <SettingField
        label="Profile in use"
        htmlFor="terminal-profile"
        description="Font and colors change in every open terminal. Shell, start folder, and environment variables apply to new ones on this computer. You can also pick a profile in the new tab menu."
      >
        <div className="flex gap-2">
          <select
            id="terminal-profile"
            value={activeProfile?.id ?? ""}
            onChange={(event) => {
              const id = event.target.value || null;
              change(() => setActiveTerminalProfile(id));
            }}
            className="h-8 w-full min-w-0 rounded-md border border-input bg-background px-3 text-[13px] focus:outline-none focus:ring-1 focus:ring-ring"
          >
            <option value="">Default</option>
            {profiles.map((profile) => (
              <option key={profile.id} value={profile.id}>
                {profile.name}
              </option>
            ))}
          </select>
          {activeProfile ? (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => change(() => deleteTerminalProfile(activeProfile.id))}
              className="h-8 shrink-0 gap-1.5 px-2.5 text-[13px]"
            >
              <Trash2 className="size-3" aria-hidden="true" />
              Delete profile
            </Button>
          ) : null}
        </div>
        <ErrorNote error={error} className="mt-2 text-[13px]" />
      </SettingField>
      {activeProfile ? (
        <ProfileFields
          key={activeProfile.id}
          profile={activeProfile}
          onChange={(patch) => change(() => updateTerminalProfile(activeProfile.id, patch))}
        />
      ) : null}
    </SettingsGroup>
  );
}

function ProfileFields({
  profile,
  onChange,
}: {
  profile: TerminalProfile;
  onChange: (patch: TerminalProfilePatch) => void;
}) {
  const [name, setName] = useState(profile.name);
  const [folder, setFolder] = useState(profile.cwd ?? "");
  const [folderError, setFolderError] = useState<string | null>(null);
  const [env, setEnv] = useState(() => formatProfileEnv(profile.env));
  const [envError, setEnvError] = useState<string | null>(null);

  const commitName = () => {
    if (name.trim() === "") setName(profile.name);
    else if (name.trim() !== profile.name) onChange({ name });
  };

  const commitFolder = () => {
    const cwd = normalizeProfileFolder(folder);
    if (cwd === null && folder.trim() !== "") {
      setFolderError("Enter a folder inside the worktree, such as packages/app.");
      return;
    }
    setFolderError(null);
    if (cwd !== profile.cwd) onChange({ cwd });
  };

  const commitEnv = () => {
    const parsed = parseProfileEnv(env);
    if (!parsed.ok) {
      setEnvError(`Line ${parsed.badLine} is not in the form NAME=value. Nothing was saved.`);
      return;
    }
    setEnvError(null);
    if (formatProfileEnv(parsed.env) !== formatProfileEnv(profile.env)) onChange({ env: parsed.env });
  };

  return (
    <>
      <SettingField label="Profile name" htmlFor="terminal-profile-name">
        <Input
          id="terminal-profile-name"
          value={name}
          maxLength={48}
          onChange={(event) => setName(event.target.value)}
          onBlur={commitName}
          onKeyDown={(event) => {
            if (event.key === "Enter") commitName();
          }}
          className="h-8 text-[13px]"
        />
      </SettingField>
      <SettingField label="Colors" description="A color left empty follows the app theme.">
        <div className="grid gap-2 sm:grid-cols-2">
          {COLOR_FIELDS.map(({ key, label }) => (
            <ThemeColorField
              key={key}
              id={`terminal-profile-color-${key}`}
              label={label}
              value={profile.colors[key] ?? ""}
              defaultValue=""
              onChange={(value) => onChange({ colors: { ...profile.colors, [key]: value } })}
              onReset={() => onChange({ colors: { ...profile.colors, [key]: null } })}
            />
          ))}
        </div>
      </SettingField>
      <SettingField
        label="Start folder"
        htmlFor="terminal-profile-folder"
        description="Folder inside the worktree where new tabs start. Empty starts in the worktree itself."
      >
        <Input
          id="terminal-profile-folder"
          value={folder}
          placeholder="packages/app"
          aria-invalid={folderError !== null}
          onChange={(event) => setFolder(event.target.value)}
          onBlur={commitFolder}
          onKeyDown={(event) => {
            if (event.key === "Enter") commitFolder();
          }}
          className="h-8 text-[13px]"
        />
        <ErrorNote error={folderError} className="mt-1.5 text-[13px]" />
      </SettingField>
      <SettingField
        label="Environment variables"
        htmlFor="terminal-profile-env"
        description="One NAME=value per line, for new shells. Stored as plain text on this computer."
      >
        <textarea
          id="terminal-profile-env"
          value={env}
          rows={3}
          spellCheck={false}
          autoCapitalize="none"
          aria-invalid={envError !== null}
          onChange={(event) => setEnv(event.target.value)}
          onBlur={commitEnv}
          className="w-full rounded-md border border-input bg-background px-3 py-1.5 font-mono text-[13px] focus:outline-none focus:ring-1 focus:ring-ring"
        />
        <ErrorNote error={envError} className="mt-1.5 text-[13px]" />
      </SettingField>
    </>
  );
}
