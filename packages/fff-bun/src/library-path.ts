/**
 * Decide whether the native library should be loaded from Bun's embedded
 * `$bunfs` filesystem. On FreeBSD, `FFF_C_LIB` overrides the embedded copy.
 */
export function shouldUseEmbeddedLibrary(
  embeddedLibPath: string | null,
  platform: string,
  override: string | undefined,
): boolean {
  return (
    (embeddedLibPath?.includes("$bunfs") ?? false) &&
    !(platform === "freebsd" && override)
  );
}

/**
 * Resolve the library path once so `loadLibrary()` and `mappedLibrary()` always
 * dlopen the same native library, even if `FFF_C_LIB` changes later.
 */
export function createLibraryPathResolver(resolve: () => string): () => string {
  let resolved: string | null = null;
  return () => {
    if (resolved) return resolved;
    resolved = resolve();
    return resolved;
  };
}
