import { graphStore, registerSchema } from "@prometheus-ags/prometheus-entity-management";
import { readConfigReloadWarning, type ConfigReloadWarning } from "./api";

export const CONFIG_RELOAD_ENTITY = "configReloadStatus";
export const CONFIG_RELOAD_ID = "current-runtime";

export interface ConfigReloadStatus extends Record<string, unknown> {
  id: string;
  warning: ConfigReloadWarning | null;
  available: boolean;
}

export function registerConfigReloadEntities(): void {
  registerSchema({ type: CONFIG_RELOAD_ENTITY });
}

export function observeConfigReload(): () => void {
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let request: AbortController | undefined;
  let last = graphStore.getState().entities[CONFIG_RELOAD_ENTITY]?.[CONFIG_RELOAD_ID] as
    | ConfigReloadStatus
    | undefined;

  function publish(warning: ConfigReloadWarning | null, available: boolean) {
    if (stopped || (last?.warning === warning && last.available === available)) return;
    last = { id: CONFIG_RELOAD_ID, warning, available };
    graphStore.getState().replaceEntity(CONFIG_RELOAD_ENTITY, CONFIG_RELOAD_ID, last);
  }

  async function refresh() {
    request = new AbortController();
    const deadline = setTimeout(() => request?.abort(), 750);
    try {
      publish(await readConfigReloadWarning(request.signal), true);
    } catch {
      publish(last?.warning ?? null, false);
    } finally {
      clearTimeout(deadline);
      if (!stopped) timer = setTimeout(() => void refresh(), 350);
    }
  }

  void refresh();
  return () => {
    stopped = true;
    clearTimeout(timer);
    request?.abort();
  };
}
