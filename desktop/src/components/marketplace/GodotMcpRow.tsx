import { useTranslation } from "react-i18next";
import type { McpServerState } from "../../api";
import godotIcon from "../../assets/brand-icons/godot.svg";
import { MarketIcon } from "./MarketplaceCard";
import { McpStatusBadge } from "./McpRow";
import "./marketplace.css";

/** 内置 Godot MCP 的 mcp.json server id：godot-<工程目录 slug>-<sha1 前 6 位> */
export const GODOT_MCP_SERVER_ID = /^godot-.+-[0-9a-f]{6}$/;

/** 内置 Godot MCP 行：与市场 MCP 行同款，打开安装/管理向导。 */
export function GodotMcpRow({
  installed,
  state,
  onOpen,
}: {
  installed: boolean;
  state?: McpServerState;
  onOpen: () => void;
}) {
  const { t } = useTranslation("marketplace");
  return (
    <div className="mc-mkt__row">
      <MarketIcon
        entry={{ id: "godot-mcp", name: t("godot.title"), source: "builtin" }}
        iconUrl={godotIcon}
      />
      <div className="mc-mkt__rowinfo">
        <div className="mc-mkt__rowname">
          <span>{t("godot.title")}</span>
        </div>
        <p className="mc-mkt__rowdesc">{t("godot.desc")}</p>
      </div>
      <div className="mc-mkt__badges">
        {installed ? <McpStatusBadge state={state} /> : null}
        <button
          type="button"
          className={installed ? "mc-mkt__ghost" : "mc-mkt__install"}
          onClick={onOpen}
        >
          {installed ? t("actions.open") : t("actions.install")}
        </button>
      </div>
    </div>
  );
}
