import { AlertTriangle } from "lucide-react";
import { useConfigReloadStatus } from "@/platform/entities";

const reason = {
  invalid_configuration: "Check the YAML configuration and save the file again.",
  provider_activation_failed: "Check the selected default provider and save the file again.",
  reload_unavailable: "Wait for the runtime to become available, then save the file again.",
};

export function ConfigReloadWarning() {
  const status = useConfigReloadStatus();
  const warning = status?.warning;
  return (
    <div role="status" aria-atomic="true" className="min-w-0 shrink-0">
      {warning && (
        <div
          data-testid="config-reload-warning"
          className="mx-4 mt-3 flex min-w-0 items-start gap-2 rounded-lg bg-warning/10 px-4 py-3 text-sm text-foreground"
        >
          <AlertTriangle aria-hidden="true" size={15} className="mt-0.5 shrink-0 text-warning" />
          <div className="min-w-0">
            <p className="font-medium">Configuration reload failed</p>
            <p>The previous default route is still active. {reason[warning]}</p>
            {status?.available === false && <p>Showing the last known reload warning.</p>}
          </div>
        </div>
      )}
      {status && !status.available && !warning && (
        <p className="mx-4 mt-3 text-sm text-muted-foreground">
          Couldn’t check configuration reload status.
        </p>
      )}
    </div>
  );
}
