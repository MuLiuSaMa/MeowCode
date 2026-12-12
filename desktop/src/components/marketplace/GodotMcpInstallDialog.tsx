import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { LuFolderOpen } from "react-icons/lu";
import { listPlugins, type GodotMcpDetectResult, type GodotMcpProgress } from "../../api";
import { Button } from "../ui/Button";
import { Checkbox } from "../ui/Checkbox";
import { Dialog } from "../ui/Dialog";
import "./godot-mcp.css";

type Phase = "idle" | "installing" | "installed" | "waiting" | "connected" | "error";

/**
 * Godot MCP 安装向导：检测 → 前置检查 → 安装 addon/写配置 → 启动 Godot → 等本地 server。
 * 工程必须是 Godot 4.3+ .NET（上游 addon 是 C#，会改 csproj），检测不通过时不给安装按钮。
 */
export function GodotMcpInstallDialog({
  open,
  workspace,
  initial,
  onClose,
  onChanged,
}: {
  open: boolean;
  workspace?: string;
  initial: GodotMcpDetectResult | null;
  onClose: () => void;
  onChanged: () => void;
}) {
  const { t } = useTranslation("marketplace");
  const [projectDir, setProjectDir] = useState(workspace ?? "");
  const [info, setInfo] = useState<GodotMcpDetectResult | null>(initial);
  const [phase, setPhase] = useState<Phase>(initial?.installed ? "installed" : "idle");
  const [port, setPort] = useState(initial?.port ?? 0);
  const [toolCount, setToolCount] = useState<number | null>(null);
  const [log, setLog] = useState<string[]>([]);
  const [error, setError] = useState("");
  const [removeAddon, setRemoveAddon] = useState(false);
  const logRef = useRef<HTMLPreElement | null>(null);

  const detect = useCallback(async (target?: string) => {
    const dir = target ?? projectDir;
    if (!dir) return;
    try {
      const result = await window.meow.godotMcpDetect(dir);
      setInfo(result);
      setPort(result.port ?? 0);
      setPhase((current) =>
        current === "connected" || current === "waiting"
          ? current
          : result.installed
            ? "installed"
            : "idle",
      );
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
      setPhase("error");
    }
  }, [projectDir]);

  useEffect(() => {
    if (!open) return;
    setLog([]);
    setError("");
    setToolCount(null);
    setRemoveAddon(false);
    setProjectDir(workspace ?? "");
    setInfo(initial);
    setPort(initial?.port ?? 0);
    setPhase(initial?.installed ? "installed" : "idle");
    void detect(workspace ?? "");
    // 只在打开时重置；onChanged 触发的 initial 更新不能把“已连接/日志”清掉
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  useEffect(() => {
    if (!open) return;
    return window.meow.onGodotMcpProgress((progress: GodotMcpProgress) => {
      if (progress.text) {
        setLog((lines) => [...lines.slice(-200), progress.text ?? ""]);
      } else if (progress.phase === "waiting") {
        setLog((lines) => [
          ...lines.slice(-200),
          `waiting for MCP server (attempt ${progress.attempt ?? "?"}, status ${
            progress.status ?? 0
          })\n`,
        ]);
      }
    });
  }, [open]);

  useEffect(() => {
    logRef.current?.scrollTo({ top: logRef.current.scrollHeight });
  }, [log]);

  const checks = info?.checks;
  const project = checks?.project;
  const rows: Array<{ ok: boolean; label: string }> = [
    { ok: Boolean(project?.exists && project?.isGodot4), label: t("godot.checkProject") },
    { ok: Boolean(project?.isDotnet), label: t("godot.checkDotnetProject") },
    {
      ok: Boolean(project?.hasCsproj || project?.hasSln),
      label: t("godot.checkCsharp"),
    },
    { ok: Boolean(checks?.dotnetReady), label: t("godot.checkSdk") },
    {
      ok: Boolean(checks?.editor.path && checks?.editor.isDotnet),
      label: t("godot.checkEditor"),
    },
  ];
  const missing = checks?.ready
    ? []
    : rows.filter((row) => !row.ok).map((row) => row.label);

  const install = async () => {
    if (!projectDir) return;
    setPhase("installing");
    setError("");
    setLog([]);
    const result = await window.meow.godotMcpInstall(projectDir);
    if (!result.ok) {
      setError(
        result.code === "prerequisites"
          ? t("godot.notReady", { missing: missing.join(", ") })
          : t("godot.installFailed", { reason: result.message ?? result.code ?? "unknown" }),
      );
      setPhase("error");
      return;
    }
    setPort(result.port ?? 0);
    setPhase("installed");
    onChanged();
    void detect();
  };

  const launch = async () => {
    if (!projectDir || !info) return;
    setPhase("waiting");
    setError("");
    const launched = await window.meow.godotMcpLaunch(projectDir);
    if (!launched.ok) {
      setError(t("godot.installFailed", { reason: launched.message ?? "launch failed" }));
      setPhase("error");
      return;
    }
    const waited = await window.meow.godotMcpWait({
      serverId: info.serverId,
      port,
      timeoutMs: 300_000,
    });
    if (!waited.ok) {
      setError(
        waited.authMismatch
          ? t("godot.installFailed", { reason: "token mismatch; restart Godot from MeowCode" })
          : t("godot.waitFailed"),
      );
      setPhase("error");
      return;
    }
    try {
      const overview = await listPlugins();
      setToolCount(overview.mcp?.[info.serverId]?.toolCount ?? 0);
    } catch {
      setToolCount(0);
    }
    setPhase("connected");
    onChanged();
  };

  const pickProject = async () => {
    const picked = await window.meow.godotMcpPickProject();
    if (!picked.ok || !picked.path) return;
    setProjectDir(picked.path);
    setInfo(null);
    setPort(0);
    setPhase("idle");
    void detect(picked.path);
  };

  const uninstall = async () => {
    if (!projectDir || !info) return;
    const result = await window.meow.godotMcpUninstall({
      projectDir,
      serverId: info.serverId,
      removeAddon,
    });
    if (!result.ok) {
      setError(result.message ?? "uninstall failed");
      return;
    }
    setPhase("idle");
    setPort(0);
    setToolCount(null);
    onChanged();
    void detect();
  };

  return (
    <Dialog
      open={open}
      onClose={() => {
        if (phase !== "installing") onClose();
      }}
      labelledBy="mc-godotdlg-title"
      className="mc-mkt__dialog mc-godotdlg"
    >
      <h2 className="mc-godotdlg__title" id="mc-godotdlg-title">
        {t("godot.dialogTitle")}
      </h2>
      <div
        className="mc-godotdlg__projectcard"
        data-missing={checks?.project.exists ? "false" : "true"}
      >
        <div className="mc-godotdlg__projecticon" aria-hidden="true">
          <LuFolderOpen size={18} />
        </div>
        <div className="mc-godotdlg__projectbody">
          <div className="mc-godotdlg__projectlabel">{t("godot.project")}</div>
          <div className="mc-godotdlg__projectpath">
            {projectDir || t("godot.noProject")}
          </div>
          <div className="mc-godotdlg__projecthint">
            {checks?.project.exists ? checks.project.path : t("godot.chooseProjectHint")}
          </div>
        </div>
        <Button onClick={() => void pickProject()}>
          {projectDir ? t("godot.changeProject") : t("godot.pickProject")}
        </Button>
      </div>

      <div className="mc-godotdlg__checks">
        <div className="mc-godotdlg__checkshead">{t("godot.checks")}</div>
        {rows.map((row) => (
          <div className="mc-godotdlg__check" data-ok={row.ok ? "true" : "false"} key={row.label}>
            <span className="mc-godotdlg__dot" aria-hidden="true" />
            {row.label}
          </div>
        ))}
        {checks?.editor.path ? (
          <div className="mc-godotdlg__editor" title={checks.editor.path}>
            {checks.editor.path}
          </div>
        ) : null}
        <div className="mc-godotdlg__summary" data-ok={checks?.ready ? "true" : "false"}>
          {checks?.ready
            ? t("godot.ready")
            : t("godot.notReady", { missing: missing.join(", ") })}
          {!checks?.editor.path || !checks?.editor.isDotnet ? (
            <button
              type="button"
              className="mc-godotdlg__pick"
              onClick={() => {
                void window.meow.godotMcpPickEditor().then((picked) => {
                  if (picked.ok) void detect();
                });
              }}
            >
              {t("godot.pickEditor")}
            </button>
          ) : null}
        </div>
      </div>

      {log.length ? (
        <pre className="mc-godotdlg__log" ref={logRef}>
          {log.join("")}
        </pre>
      ) : null}

      {error ? <p className="mc-godotdlg__error">{error}</p> : null}
      {phase === "waiting" || phase === "installed" ? (
        <p className="mc-godotdlg__hint">{t("godot.startServer")}</p>
      ) : null}
      {phase === "waiting" ? (
        <p className="mc-godotdlg__hint">{t("godot.waitingHint")}</p>
      ) : null}
      {phase === "connected" ? (
        <p className="mc-godotdlg__hint" data-kind="ready">
          {t("godot.readyHint", { count: toolCount ?? 0 })}
        </p>
      ) : null}

      <p className="mc-godotdlg__license">{t("godot.license")}</p>

      <div className="mc-godotdlg__actions">
        {info?.installed || phase === "installed" || phase === "waiting" || phase === "connected" ? (
          <>
            <div className="mc-godotdlg__uninstall">
              <Checkbox
                checked={removeAddon}
                disabled={phase === "waiting"}
                onChange={(checked) => setRemoveAddon(checked)}
                label={t("godot.removeAddon")}
                title={t("godot.removeAddonHint")}
              />
              <button
                type="button"
                className="mc-godotdlg__textbtn"
                disabled={phase === "waiting"}
                onClick={() => void uninstall()}
              >
                {t("godot.uninstall")}
              </button>
            </div>
            <Button variant="primary" onClick={() => void launch()} disabled={phase === "waiting"}>
              {phase === "waiting" ? t("godot.waiting") : t("godot.launch")}
            </Button>
          </>
        ) : (
          <>
            <Button onClick={() => void onClose()}>{t("actions.cancel")}</Button>
            <Button
              variant="primary"
              onClick={() => void install()}
              disabled={!checks?.ready || phase === "installing" || !projectDir}
            >
              {phase === "installing" ? t("godot.installing") : t("godot.installButton")}
            </Button>
          </>
        )}
      </div>
    </Dialog>
  );
}
