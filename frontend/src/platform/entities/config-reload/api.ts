export type ConfigReloadWarning =
  | "invalid_configuration"
  | "provider_activation_failed"
  | "reload_unavailable";

export async function readConfigReloadWarning(
  signal: AbortSignal,
): Promise<ConfigReloadWarning | null> {
  const response = await fetch("/api/config/reload-status", {
    cache: "no-store",
    signal,
  });
  if (!response.ok) throw new Error("Reload status unavailable");
  const body: unknown = await response.json();
  if (body && typeof body === "object" && "warning" in body) {
    const warning = body.warning;
    if (
      warning === null ||
      warning === "invalid_configuration" ||
      warning === "provider_activation_failed" ||
      warning === "reload_unavailable"
    ) {
      return warning;
    }
  }
  throw new Error("Invalid reload status");
}
