import { useEffect, useLayoutEffect, useRef, useState, type MouseEvent } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { LuFolderOpen } from "react-icons/lu";
import { revealPathForLink } from "../markdown-file-links";
import { usePopover } from "./ui/usePopover";

type Target = { path: string; x: number; y: number };

export function useChatFileMenu(workspace?: string | null, onToast?: (message: string) => void) {
  const { t } = useTranslation("panel");
  const [target, setTarget] = useState<Target | null>(null);
  const button = useRef<HTMLButtonElement>(null);
  usePopover(button, !!target, () => setTarget(null));

  const onContextMenu = (event: MouseEvent<HTMLDivElement>) => {
    const el = event.target;
    if (event.defaultPrevented || !(el instanceof Element)) return;
    if (!el.closest(".mc-assistant__body .mc-markdown")) return;
    const path = revealPathForLink(el, workspace);
    if (!path) return;
    event.preventDefault();
    setTarget({ path, x: event.clientX, y: event.clientY });
  };

  useLayoutEffect(() => {
    setTarget(null);
  }, [workspace]);

  useLayoutEffect(() => {
    const node = button.current;
    if (!node || !target) return;
    const { width, height } = node.getBoundingClientRect();
    node.style.left = `${Math.max(4, Math.min(target.x, window.innerWidth - width - 4))}px`;
    node.style.top = `${Math.max(4, Math.min(target.y, window.innerHeight - height - 4))}px`;
  }, [target]);

  useEffect(() => {
    if (!target) return;
    const close = () => setTarget(null);
    window.addEventListener("scroll", close, true);
    window.addEventListener("resize", close);
    window.addEventListener("blur", close);
    return () => {
      window.removeEventListener("scroll", close, true);
      window.removeEventListener("resize", close);
      window.removeEventListener("blur", close);
    };
  }, [target]);

  const reveal = async () => {
    if (!target || !workspace) return;
    setTarget(null);
    try {
      const error = await window.meow.showInFolder(target.path, workspace);
      if (error) onToast?.(error);
    } catch (error) {
      onToast?.(error instanceof Error ? error.message : String(error));
    }
  };

  const menu = target && createPortal(
    <button
      className="mc-chat-file-menu"
      ref={button}
      type="button"
      title={target.path}
      onClick={() => void reveal()}
      onContextMenu={(event) => event.preventDefault()}
    >
      <LuFolderOpen size={14} aria-hidden="true" />
      {t("filePreview.showInFolder")}
    </button>,
    document.body,
  );
  return { onContextMenu, menu };
}
