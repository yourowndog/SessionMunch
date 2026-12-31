// Resolve the server bearer per request. A statically embedded token wins
// (inline installs), then the environment, then the 0600 auth-token file
// that `install-hooks --apply` persists under the data dir (#552).
function resolveToken(): string | null {
  if (TOKEN) return TOKEN;
  const envToken = process.env.SESSIONMUNCH_AUTH_TOKEN;
  if (envToken && envToken.trim()) return envToken.trim();
  try {
    const dataDir = process.env.SESSIONMUNCH_DATA_DIR?.trim();
    const base = dataDir
      ? dataDir
      : process.platform === "darwin"
        ? join(homedir(), "Library", "Application Support", "sessionmunch")
        : process.platform === "win32"
          ? join(process.env.LOCALAPPDATA ?? join(homedir(), "AppData", "Local"), "sessionmunch")
          : join(process.env.XDG_DATA_HOME?.trim() || join(homedir(), ".local", "share"), "sessionmunch");
    const tokenPath = join(base, "auth-token");
    if (existsSync(tokenPath)) {
      const fromFile = readMarkerText(tokenPath, "utf-8").trim();
      if (fromFile) return fromFile;
    }
  } catch {
    // Best effort: an unreadable token file leaves auth absent.
  }
  return null;
}
