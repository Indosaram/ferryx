import { useState } from "react";
import { Filter, X } from "lucide-react";
import { useTranslation } from "react-i18next";

export interface SearchFilters {
  from?: string;
  to?: string;
  hasAttachment?: boolean;
  isUnread?: boolean;
  isStarred?: boolean;
  dateFrom?: string;
  dateTo?: string;
}

interface AdvancedSearchProps {
  filters: SearchFilters;
  onChange: (filters: SearchFilters) => void;
  /** Phone layout: 44px trigger regardless of pointer type. */
  touch?: boolean;
}

export function AdvancedSearchPanel({ filters, onChange, touch = false }: AdvancedSearchProps) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const activeCount = Object.values(filters).filter(Boolean).length;

  function updateFilter<K extends keyof SearchFilters>(key: K, value: SearchFilters[K]) {
    onChange({ ...filters, [key]: value || undefined });
  }

  function clearAll() {
    onChange({});
  }

  return (
    <div>
      <button
        type="button"
        onClick={() => setOpen(!open)}
        className={`mail-pressable relative flex items-center justify-center rounded-md ${touch ? "h-11 w-11" : "h-7 w-7 pointer-coarse:h-11 pointer-coarse:w-11"} ${
          activeCount > 0
            ? "text-primary hover:bg-primary/80/10"
            : "text-muted-foreground hover:bg-surface-hover hover:text-foreground"
        }`}
        title={t("search.filters.title")}
        aria-label={t("search.filters.title")}
      >
        <Filter size={14} />
        {activeCount > 0 && (
          <span className="absolute -right-1 -top-1 flex h-3.5 w-3.5 items-center justify-center rounded-full bg-primary text-[8px] font-bold text-primary-foreground tabular-nums">
            {activeCount}
          </span>
        )}
      </button>

      {open && (
        <div className="absolute left-0 right-0 top-full z-40 border-b border-border bg-background p-3 shadow-lg">
          <div className="mb-2 flex items-center justify-between">
            <span className="text-xs font-medium text-muted-foreground">{t("search.filters.heading")}</span>
            {activeCount > 0 && (
              <button
                type="button"
                onClick={clearAll}
                className="flex items-center gap-1 text-xs text-muted-foreground hover:text-muted-foreground"
              >
                <X size={10} /> {t("search.filters.clearAll")}
              </button>
            )}
          </div>
          <div className="grid grid-cols-2 gap-2">
            <input
              type="text"
              placeholder={t("search.filters.fromPlaceholder")}
              value={filters.from ?? ""}
              onChange={(e) => updateFilter("from", e.target.value)}
              className="rounded border border-border bg-card px-2 py-1.5 text-xs text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
            />
            <input
              type="text"
              placeholder={t("search.filters.toPlaceholder")}
              value={filters.to ?? ""}
              onChange={(e) => updateFilter("to", e.target.value)}
              className="rounded border border-border bg-card px-2 py-1.5 text-xs text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
            />
            <input
              type="date"
              value={filters.dateFrom ?? ""}
              onChange={(e) => updateFilter("dateFrom", e.target.value)}
              className="rounded border border-border bg-card px-2 py-1.5 text-xs text-foreground focus:border-ring focus:outline-none"
              title={t("search.filters.fromDate")}
              aria-label={t("search.filters.fromDate")}
            />
            <input
              type="date"
              value={filters.dateTo ?? ""}
              onChange={(e) => updateFilter("dateTo", e.target.value)}
              className="rounded border border-border bg-card px-2 py-1.5 text-xs text-foreground focus:border-ring focus:outline-none"
              title={t("search.filters.toDate")}
              aria-label={t("search.filters.toDate")}
            />
          </div>
          <div className="mt-2 flex flex-wrap gap-3">
            <label className="flex items-center gap-1.5 text-xs text-muted-foreground pointer-coarse:min-h-11">
              <input
                type="checkbox"
                checked={filters.hasAttachment ?? false}
                onChange={(e) => updateFilter("hasAttachment", e.target.checked || undefined)}
                className="rounded border-input bg-card text-primary focus:ring-ring"
              />
              {t("search.filters.hasAttachment")}
            </label>
            <label className="flex items-center gap-1.5 text-xs text-muted-foreground pointer-coarse:min-h-11">
              <input
                type="checkbox"
                checked={filters.isUnread ?? false}
                onChange={(e) => updateFilter("isUnread", e.target.checked || undefined)}
                className="rounded border-input bg-card text-primary focus:ring-ring"
              />
              {t("search.filters.unreadOnly")}
            </label>
            <label className="flex items-center gap-1.5 text-xs text-muted-foreground pointer-coarse:min-h-11">
              <input
                type="checkbox"
                checked={filters.isStarred ?? false}
                onChange={(e) => updateFilter("isStarred", e.target.checked || undefined)}
                className="rounded border-input bg-card text-primary focus:ring-ring"
              />
              {t("search.filters.starredOnly")}
            </label>
          </div>
        </div>
      )}
    </div>
  );
}

