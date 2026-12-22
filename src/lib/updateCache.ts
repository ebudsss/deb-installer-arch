import type { PackageUpdateInfo } from "./api";

/**
 * Hasil cek update bertahan selama aplikasi terbuka, jadi pindah halaman
 * tidak menghapusnya.
 */
let cache = new Map<string, PackageUpdateInfo>();

export function getUpdateCache(): Map<string, PackageUpdateInfo> {
  return cache;
}

export function setUpdateCache(next: Map<string, PackageUpdateInfo>): void {
  cache = next;
}
