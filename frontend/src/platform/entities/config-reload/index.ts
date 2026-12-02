import { useEffect } from "react";
import { useGraphStore } from "@prometheus-ags/prometheus-entity-management";
import {
  CONFIG_RELOAD_ENTITY,
  CONFIG_RELOAD_ID,
  observeConfigReload,
  type ConfigReloadStatus,
} from "./domain";

export { registerConfigReloadEntities } from "./domain";

export function useConfigReloadStatus(): ConfigReloadStatus | undefined {
  useEffect(observeConfigReload, []);
  return useGraphStore((state) =>
    state.entities[CONFIG_RELOAD_ENTITY]?.[CONFIG_RELOAD_ID] as ConfigReloadStatus | undefined,
  );
}
