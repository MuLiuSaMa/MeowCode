import { useState } from "react";
import { useTranslation } from "react-i18next";
import { LuPencil, LuPlus, LuTrash2 } from "react-icons/lu";
import { findTemplate } from "../../data/providerCatalog";
import { providerModelIconKey } from "../../data/providerIcons";
import { Badge } from "../ui/Badge";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { IconButton } from "../ui/IconButton";
import { ProviderIcon } from "../ui/ProviderIcon";
import { Section } from "../ui/Section";
import { Toggle } from "../ui/Toggle";
import { ModelFormDialog } from "./ModelFormDialog";
import { ProviderPickerDialog } from "./ProviderPickerDialog";
import type { ProviderSettings } from "../../api";
import "./ModelsSection.css";

export function ModelsSection({
  providers,
  activeProviderId,
  effort: _effort,
  turnRunning,
  onChange,
  onChangeEffort: _onChangeEffort,
  onToggleProvider,
}: {
  providers: ProviderSettings[];
  activeProviderId: string;
  effort: string;
  /** 任意会话有回合在跑：保存模型会重启 agent 服务并中断它，需要先确认 */
  turnRunning: boolean;
  onChange: (providers: ProviderSettings[], activeId?: string) => void;
  onChangeEffort: (providerId: string, value: string) => void;
  /** 启用/停用单个模型：只写偏好并热切换，不重启 agent server */
  onToggleProvider: (providerId: string, enabled: boolean) => void;
}) {
  const { t } = useTranslation("settings");
  /** magpie 的模型来自它写的覆盖层文件：这里只读，启用开关与思考强度仍会保存 */
  const isManagedId = (id: string) => id.startsWith("magpie/");
  const isManagedProvider = (item: ProviderSettings) => isManagedId(item.id);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [editing, setEditing] = useState<ProviderSettings | null>(null);
  const [pendingDelete, setPendingDelete] = useState<string | null>(null);
  /** 删除整个服务商（该组下所有模型）的待确认分组键 */
  const [pendingDeleteGroup, setPendingDeleteGroup] = useState<string | null>(null);
  /** 回合进行中被拦下的改动：确认后再真正提交 */
  const [pendingCommit, setPendingCommit] = useState<{
    next: ProviderSettings[];
    activeId?: string;
  } | null>(null);

  const commit = (next: ProviderSettings[], activeId?: string) => {
    if (turnRunning) {
      setPendingCommit({ next, ...(activeId ? { activeId } : {}) });
      return;
    }
    onChange(next, activeId);
  };

  /** 同一服务商 = 同名 + 同端点（引擎层仍是一条记录一个模型，界面上按组编辑）。 */
  const groupKeyOf = (item: ProviderSettings) =>
    `${item.templateId ?? "custom"}\u0000${item.name.trim().toLowerCase()}\u0000${item.baseUrl.trim().toLowerCase()}`;
  const editingGroup = editing
    ? providers.filter((item) => groupKeyOf(item) === groupKeyOf(editing))
    : [];
  const groupIds = new Set(editingGroup.map((item) => item.id));

  const handleSave = (entries: ProviderSettings[]) => {
    if (!editing || isManagedProvider(editing)) return;
    let next: ProviderSettings[];
    if (editingGroup.length) {
      const index = providers.findIndex((item) => item.id === editing.id);
      const rest = providers.filter((item) => !groupIds.has(item.id));
      const before = providers
        .slice(0, index)
        .filter((item) => !groupIds.has(item.id)).length;
      next = [...rest.slice(0, before), ...entries, ...rest.slice(before)];
    } else {
      next = [...providers, ...entries];
    }
    // 激活模型必须仍然启用：停用/删除后回退到第一个可用的
    const fallbackId = next.find((item) => item.enabled !== false)?.id ?? next[0]?.id;
    const activeId = next.some(
      (item) => item.id === activeProviderId && item.enabled !== false,
    )
      ? activeProviderId
      : fallbackId;
    commit(next, activeId);
    setEditing(null);
  };

  const handleDelete = (id: string) => {
    if (isManagedId(id)) return;
    const next = providers.filter((item) => item.id !== id);
    const activeId =
      activeProviderId === id
        ? (next.find((item) => item.enabled !== false)?.id ?? next[0]?.id)
        : activeProviderId;
    commit(next, activeId);
    setPendingDelete(null);
  };

  /**
   * 删除整个服务商：一次性移除该组下的全部模型条目。
   * 逐条点删除删一个多模型服务商要点很多次，而且中间每一次都要重启一次 agent server。
   */
  const handleDeleteGroup = (groupKey: string) => {
    const doomed = providers.filter(
      (item) => groupKeyOf(item) === groupKey && !isManagedProvider(item),
    );
    if (!doomed.length) return;
    const ids = new Set(doomed.map((item) => item.id));
    const next = providers.filter((item) => !ids.has(item.id));
    const activeId = ids.has(activeProviderId)
      ? (next.find((item) => item.enabled !== false)?.id ?? next[0]?.id)
      : activeProviderId;
    commit(next, activeId);
    setPendingDeleteGroup(null);
  };

  const deleteTarget = pendingDelete ? providers.find((item) => item.id === pendingDelete) : null;
  const deleteGroupTarget = pendingDeleteGroup
    ? providers.filter((item) => groupKeyOf(item) === pendingDeleteGroup)
    : [];

  const groups = (() => {
    const map = new Map<string, { key: string; items: ProviderSettings[] }>();
    for (const provider of providers) {
      const key = groupKeyOf(provider);
      const group = map.get(key);
      if (group) group.items.push(provider);
      else map.set(key, { key, items: [provider] });
    }
    return [...map.values()];
  })();

  return (
    <div className="mc-settings__inner">
      <Section title={t("models.section")} description={t("models.desc")}>
        <div className="mc-models">
          <div className="mc-models__toolbar">
            <span className="mc-models__count">
              <strong>{t("models.count", { count: providers.length })}</strong>
            </span>
            <Button variant="primary" size="sm" icon={<LuPlus size={14} />} onClick={() => setPickerOpen(true)}>
              {t("models.add")}
            </Button>
          </div>

          {providers.length === 0 ? (
            <p className="mc-models__empty">{t("models.empty")}</p>
          ) : (
            <div className="mc-models__groups">
              {groups.map((group) => {
                const first = group.items[0];
                const template = findTemplate(first.templateId);
                const managed = group.items.every(isManagedProvider);
                return (
                  <section className="mc-models__group" key={group.key}>
                    <div className="mc-models__grouphead">
                      <span className="mc-models__groupname">{first.name}</span>
                      <span
                        className="mc-models__groupcount"
                        title={t("models.count", { count: group.items.length })}
                      >
                        {group.items.length}
                      </span>
                      {managed ? (
                        <span className="mc-models__managed" title={t("models.managedHint")}>
                          <Badge tone="neutral">{t("models.managedBadge")}</Badge>
                        </span>
                      ) : (
                        <>
                          <button
                            type="button"
                            className="mc-models__groupedit"
                            onClick={() => setEditing(first)}
                          >
                            <LuPencil size={13} />
                            {t("models.editGroup")}
                          </button>
                          <IconButton
                            label={t("models.deleteGroupAria", { name: first.name })}
                            size="sm"
                            onClick={() => setPendingDeleteGroup(group.key)}
                          >
                            <LuTrash2 size={14} />
                          </IconButton>
                        </>
                      )}
                    </div>
                    <div className="mc-models__grouplist">
                      {group.items.map((provider) => {
                        const isActive = provider.id === activeProviderId;
                        return (
                          <div className="mc-models__modelrow" key={provider.id}>
                            <ProviderIcon
                              template={template}
                              iconKey={providerModelIconKey(provider)}
                              size={18}
                            />
                            <span className="mc-models__name">
                              <span className="mc-truncate">
                                {provider.displayName || provider.model}
                              </span>
                              {isActive ? <Badge tone="running">{t("models.active")}</Badge> : null}
                            </span>
                            <span className="mc-models__rowactions">
                              <Toggle
                                checked={provider.enabled !== false}
                                label={t("models.enableAria", {
                                  name: provider.displayName || provider.model,
                                })}
                                onChange={(checked) => onToggleProvider(provider.id, checked)}
                              />
                              {managed ? null : (
                                <IconButton
                                  label={t("actions.delete")}
                                  size="sm"
                                  onClick={() => setPendingDelete(provider.id)}
                                >
                                  <LuTrash2 size={14} />
                                </IconButton>
                              )}
                            </span>
                          </div>
                        );
                      })}
                    </div>
                  </section>
                );
              })}
            </div>
          )}
        </div>
      </Section>

      <Dialog open={deleteTarget !== null} onClose={() => setPendingDelete(null)} labelledBy="mc-models-delete-title">
        <h2 className="mc-dialog__title" id="mc-models-delete-title">{t("models.deleteTitle")}</h2>
        <p className="mc-dialog__desc">
          {t("models.deleteMessage", { name: deleteTarget?.displayName || deleteTarget?.model || "" })}
        </p>
        <div className="mc-dialog__footer">
          <Button onClick={() => setPendingDelete(null)}>{t("actions.cancel")}</Button>
          <Button variant="danger" onClick={() => deleteTarget && handleDelete(deleteTarget.id)}>
            {t("actions.confirmDelete")}
          </Button>
        </div>
      </Dialog>

      <Dialog open={pendingDeleteGroup !== null} onClose={() => setPendingDeleteGroup(null)} labelledBy="mc-models-delete-group-title">
        <h2 className="mc-dialog__title" id="mc-models-delete-group-title">{t("models.deleteGroupTitle")}</h2>
        <p className="mc-dialog__desc">
          {t("models.deleteGroupMessage", {
            name: deleteGroupTarget[0]?.name ?? "",
            count: deleteGroupTarget.length,
          })}
        </p>
        <div className="mc-dialog__footer">
          <Button onClick={() => setPendingDeleteGroup(null)}>{t("actions.cancel")}</Button>
          <Button
            variant="danger"
            onClick={() => pendingDeleteGroup && handleDeleteGroup(pendingDeleteGroup)}
          >
            {t("actions.confirmDelete")}
          </Button>
        </div>
      </Dialog>

      <Dialog open={pendingCommit !== null} onClose={() => setPendingCommit(null)} labelledBy="mc-models-restart-title">
        <h2 className="mc-dialog__title" id="mc-models-restart-title">{t("models.restartTitle")}</h2>
        <p className="mc-dialog__desc">{t("models.restartMessage")}</p>
        <div className="mc-dialog__footer">
          <Button onClick={() => setPendingCommit(null)}>{t("actions.cancel")}</Button>
          <Button
            variant="danger"
            onClick={() => {
              if (!pendingCommit) return;
              onChange(pendingCommit.next, pendingCommit.activeId);
              setPendingCommit(null);
            }}
          >
            {t("models.restartConfirm")}
          </Button>
        </div>
      </Dialog>

      {pickerOpen ? (
        <ProviderPickerDialog
          onClose={() => setPickerOpen(false)}
          onPick={(template) => {
            setPickerOpen(false);
            setEditing({
              id: `provider-${Date.now()}`,
              name: template.name,
              baseUrl: template.baseUrl,
              model: "",
              protocol: template.protocol,
              templateId: template.id,
              inputModalities: ["text"],
              enabled: true,
            });
          }}
        />
      ) : null}

      {editing ? (
        <ModelFormDialog
          draft={editing}
          entries={editingGroup}
          onClose={() => setEditing(null)}
          onSave={handleSave}
        />
      ) : null}
    </div>
  );
}
