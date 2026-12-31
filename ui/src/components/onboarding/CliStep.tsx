import { useEffect, useRef, useState } from "react";

import { getCliLauncherStatus, installCliLauncher } from "../../lib/tauri";
import type { CliLauncherStatus } from "../../lib/types";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { appLanguage, tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import {
  WizardRow,
  WizardRowList,
  WizardStatus,
} from "./WizardPrimitives";

export type CliStepProps = {
  loadCliStatus?: () => Promise<CliLauncherStatus>;
  installCli?: () => Promise<CliLauncherStatus>;
  advancedFeatures?: boolean;
  onInstalled?: (status: CliLauncherStatus) => void;
};

function cliExamples(advancedFeatures: boolean | undefined): ReadonlyArray<{ command: string; description: string }> {
  const core = [
    {
      command: "ferryx open src/main.rs:42",
      description: tr(
        "Open a file in Ferryx, optionally at a line and column.",
        "Ferryx에서 파일을 엽니다. 필요하면 줄과 열 번호도 지정할 수 있습니다.",
      ),
    },
  ];
  if (advancedFeatures === false) return core;
  return [
    ...core,
    {
      command: "ferryx browser list",
      description: tr(
        "List built-in browser tabs; scripts and agents drive them with ferryx browser.",
        "내장 브라우저 탭 목록을 보여줍니다. 스크립트와 에이전트는 ferryx browser로 탭을 제어합니다.",
      ),
    },
  ];
}

function isDmgExecutablePath(exe: string | null | undefined): boolean {
  if (!exe) return false;
  return exe.startsWith("/Volumes/") && exe.includes(".app/");
}

export function CliStep(props: CliStepProps): JSX.Element {
  const [cliStatus, setCliStatus] = useState<CliLauncherStatus | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [installError, setInstallError] = useState<PlainError | null>(null);

  const mountedRef = useRef(true);
  const loadCliStatusRef = useRef(props.loadCliStatus ?? getCliLauncherStatus);
  const installCli = props.installCli ?? installCliLauncher;
  const onInstalledRef = useRef(props.onInstalled);
  onInstalledRef.current = props.onInstalled;

  useEffect(() => {
    mountedRef.current = true;
    let cancelled = false;

    loadCliStatusRef.current().then(
      (status) => {
        if (cancelled) return;
        setCliStatus(status);
        setLoaded(true);
      },
      () => {
        if (cancelled) return;
        setCliStatus(null);
        setLoaded(true);
      },
    );

    return () => {
      cancelled = true;
      mountedRef.current = false;
    };
  }, []);

  async function handleInstall(): Promise<void> {
    setInstalling(true);
    setInstallError(null);
    try {
      const next = await installCli();
      if (mountedRef.current) {
        setCliStatus(next);
        if (next.isInstalled) onInstalledRef.current?.(next);
      }
    } catch (err) {
      if (mountedRef.current) {
        setInstallError(
          plainError(err, tr("Installing the Ferryx CLI failed.", "Ferryx CLI를 설치하지 못했습니다.")),
        );
      }
    } finally {
      if (mountedRef.current) setInstalling(false);
    }
  }

  const cli = cliStatus;
  const examples = cliExamples(props.advancedFeatures);
  const runningFromDmg = isDmgExecutablePath(cli?.activeExecutable);

  return (
    <div>
      <p className="mb-3 text-[13px] leading-relaxed text-foreground">
        {appLanguage() === "ko" ? (
          <>
            <code className="font-mono text-[12px]">ferryx</code> 명령을 사용하면 어느 터미널에서나 사용자, 스크립트, 에이전트가 Ferryx에서 파일을 열
            {props.advancedFeatures === false ? " 수 있습니다." : "고 내장 브라우저를 제어할 수 있습니다."}
          </>
        ) : (
          <>
            The <code className="font-mono text-[12px]">ferryx</code> command lets you, your
            scripts, and your agents open files in Ferryx
            {props.advancedFeatures === false ? " from any terminal." : " and drive its built-in browser from any terminal."}
          </>
        )}
      </p>

      <ul className="mb-4 grid gap-2" aria-label={tr("Examples", "예시")}>
        {examples.map((example) => (
          <li key={example.command}>
            <code className="block rounded-md bg-muted px-2 py-1 font-mono text-[11px] text-foreground">
              {example.command}
            </code>
            <p className="mt-1 text-[12px] text-muted-foreground">
              {example.description}
            </p>
          </li>
        ))}
      </ul>

      {!loaded ? (
        <p data-testid="onboarding-cli-loading" className="text-[12px] text-muted-foreground">
          {tr("Checking launcher status…", "런처 상태를 확인하는 중…")}
        </p>
      ) : cli && cli.isSupported ? (
        <>
          <WizardRowList>
            <WizardRow
              testId={cli.isInstalled ? "onboarding-cli-installed" : undefined}
              title={tr("Ferryx CLI", "Ferryx CLI")}
              description={
                cli.isInstalled
                  ? tr(`Installed at ${cli.launcherPath}`, `${cli.launcherPath}에 설치됨`)
                  : tr(
                      `Ferryx does not change your shell profile. Make sure the folder that contains ${cli.launcherPath} is on your PATH, then open a new terminal.`,
                      `Ferryx는 셸 프로필을 변경하지 않습니다. ${cli.launcherPath}이 있는 폴더를 PATH에 추가한 뒤 새 터미널을 여세요.`,
                    )
              }
              status={
                cli.isInstalled ? (
                  <WizardStatus tone="success" label={tr("Installed", "설치됨")} />
                ) : (
                  <WizardStatus tone="neutral" label={tr("Not installed", "설치되지 않음")} />
                )
              }
              action={
                !cli.isInstalled ? (
                  <Button
                    variant="secondary"
                    size="sm"
                    className="h-7 text-[11px]"
                    data-testid="onboarding-install-cli"
                    disabled={installing}
                    onClick={() => void handleInstall()}
                  >
                    {installing ? tr("Installing…", "설치하는 중…") : tr("Install CLI", "CLI 설치")}
                  </Button>
                ) : null
              }
            />
          </WizardRowList>

          {cli.isInstalled ? (
            <div className="mt-2 space-y-1">
              <p data-testid="onboarding-cli-path-note" className="text-[11px] text-muted-foreground">
                {appLanguage() === "ko" ? (
                  <>
                    Ferryx는 셸 프로필을 수정하지 않습니다. 새 터미널에서 <code className="font-mono">ferryx</code>를 찾을 수 없다면 해당 폴더를 PATH에 추가하세요:
                  </>
                ) : (
                  <>
                    Ferryx does not edit your shell profile. If <code className="font-mono">ferryx</code> is not found in a new terminal, add its folder to PATH:
                  </>
                )}
              </p>
              <code
                data-testid="onboarding-cli-path-hint"
                className="block select-all rounded-md bg-muted px-2 py-1 font-mono text-[11px] text-muted-foreground"
              >
                {'export PATH="$HOME/.local/bin:$PATH"'}
              </code>
            </div>
          ) : null}

          {runningFromDmg ? (
            <p role="alert" data-testid="onboarding-cli-dmg-warning" className="mt-2 text-[12px] text-status-warning">
              {tr(
                `Ferryx appears to be running from a mounted disk image (${cli.activeExecutable}). Drag Ferryx.app to Applications before installing the CLI so the symlink does not break when the volume is ejected.`,
                `Ferryx가 마운트된 디스크 이미지(${cli.activeExecutable})에서 실행 중인 것 같습니다. 볼륨을 추출할 때 심볼릭 링크가 깨지지 않도록 CLI를 설치하기 전에 Ferryx.app을 응용 프로그램 폴더로 옮기세요.`,
              )}
            </p>
          ) : null}

          {installError ? (
            <ErrorNote error={installError} className="mt-2 text-status-warning" />
          ) : null}
        </>
      ) : (
        <p
          data-testid="onboarding-cli-unavailable"
          className="text-[12px] text-muted-foreground"
        >
          {cli
            ? tr(
                "The command-line launcher can't be installed from here on this system. You can continue without it.",
                "이 시스템에서는 여기서 명령줄 런처를 설치할 수 없습니다. 설치하지 않고 계속할 수 있습니다.",
              )
            : tr(
                "The launcher status isn't available right now. You can install it later from Settings > General.",
                "지금은 런처 상태를 확인할 수 없습니다. 나중에 설정 > 일반에서 설치할 수 있습니다.",
              )}
        </p>
      )}
    </div>
  );
}
