import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button } from "../ui/Button";
import { Checkbox } from "../ui/Checkbox";
import { Dialog } from "../ui/Dialog";
import { TextField } from "../ui/TextField";
import "./ModelsSection.css";

const ROW_HEIGHT = 30;
const OVERSCAN = 6;
const DEFAULT_VIEWPORT = 320;

/**
 * 「获取模型列表」后的勾选弹窗。
 *
 * 服务商一次可能返回几百上千个模型（OpenRouter / Ollama 等）。旧实现把它们全部
 * 塞进表单的模型行，几百个输入框同时渲染会直接卡死；这里只做一份轻量清单，
 * 勾选后才加入表单。清单用固定行高窗口化，任何数量都只渲染可见的十几行。
 */
export function ModelFetchDialog({
  models,
  existing,
  onClose,
  onAdd,
}: {
  models: string[];
  /** 已经在表单模型行里的 id：显示「已在列表」并禁止重复勾选 */
  existing: Set<string>;
  onClose: () => void;
  onAdd: (models: string[]) => void;
}) {
  const { t } = useTranslation("settings");
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [scrollTop, setScrollTop] = useState(0);
  const [viewport, setViewport] = useState(DEFAULT_VIEWPORT);
  const listRef = useRef<HTMLDivElement>(null);

  const filtered = useMemo(() => {
    const key = query.trim().toLowerCase();
    if (!key) return models;
    return models.filter((id) => id.toLowerCase().includes(key));
  }, [models, query]);

  const selectable = useMemo(
    () => filtered.filter((id) => !existing.has(id)),
    [filtered, existing],
  );
  const allSelected =
    selectable.length > 0 && selectable.every((id) => selected.has(id));

  useEffect(() => {
    const el = listRef.current;
    if (!el) return;
    const measure = () => setViewport(el.clientHeight || DEFAULT_VIEWPORT);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  const resetScroll = () => {
    setScrollTop(0);
    if (listRef.current) listRef.current.scrollTop = 0;
  };

  const toggle = (id: string, checked: boolean) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (checked) next.add(id);
      else next.delete(id);
      return next;
    });
  };

  const toggleAll = () => {
    setSelected((prev) => {
      const next = new Set(prev);
      for (const id of selectable) {
        if (allSelected) next.delete(id);
        else next.add(id);
      }
      return next;
    });
  };

  const start = Math.max(0, Math.floor(scrollTop / ROW_HEIGHT) - OVERSCAN);
  const end = Math.min(
    filtered.length,
    Math.ceil((scrollTop + viewport) / ROW_HEIGHT) + OVERSCAN,
  );
  const visible = filtered.slice(start, end);

  return (
    <Dialog open onClose={onClose} labelledBy="mc-fetchmodels-title" className="mc-dialog--wide">
      <h2 className="mc-dialog__title" id="mc-fetchmodels-title">
        {t("models.form.fetchTitle")}
      </h2>
      <p className="mc-dialog__desc">{t("models.form.fetchHint")}</p>
      <TextField
        label={t("models.picker.search")}
        value={query}
        onChange={(event) => {
          setQuery(event.target.value);
          resetScroll();
        }}
        placeholder={t("models.picker.searchPlaceholder")}
        autoFocus
      />
      <div className="mc-fetchmodels__bar">
        <Button size="sm" variant="ghost" onClick={toggleAll} disabled={!selectable.length}>
          {allSelected ? t("models.form.fetchClear") : t("models.form.fetchSelectAll")}
        </Button>
      </div>
      {filtered.length === 0 ? (
        <p className="mc-models__empty">{t("models.picker.noMatch")}</p>
      ) : (
        <div
          className="mc-fetchmodels"
          ref={listRef}
          onScroll={(event) => setScrollTop(event.currentTarget.scrollTop)}
        >
          <div
            className="mc-fetchmodels__inner"
            style={{ height: filtered.length * ROW_HEIGHT }}
          >
            {visible.map((id, index) => {
              const added = existing.has(id);
              return (
                <div
                  key={id}
                  className="mc-fetchmodels__row"
                  style={{ transform: `translateY(${(start + index) * ROW_HEIGHT}px)` }}
                >
                  <Checkbox
                    className="mc-fetchmodels__check"
                    checked={!added && selected.has(id)}
                    disabled={added}
                    onChange={(checked) => toggle(id, checked)}
                    label={id}
                    title={id}
                  />
                  {added ? (
                    <span className="mc-fetchmodels__added">
                      {t("models.form.fetchAdded")}
                    </span>
                  ) : null}
                </div>
              );
            })}
          </div>
        </div>
      )}
      <div className="mc-dialog__footer">
        <Button variant="ghost" onClick={onClose}>
          {t("actions.cancel")}
        </Button>
        <Button
          variant="primary"
          disabled={selected.size === 0}
          onClick={() => onAdd([...selected])}
        >
          {t("models.form.fetchAdd", { count: selected.size })}
        </Button>
      </div>
    </Dialog>
  );
}
