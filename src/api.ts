import { invoke } from '@tauri-apps/api/core';

export interface SyncReport { uploaded: number; downloaded: number; deleted: number; conflicts: number; waiting?: number; errors: string[] }
export interface SyncProgress { active: boolean; phase: '' | 'checking' | 'downloading' | 'uploading'; files_total: number; files_done: number; bytes_total: number; bytes_done: number; current: string | null }
export interface NotSynced { path: string; reason: string }
export interface EngineStatus {
    paired: boolean; device_id: string | null; last_sync: string | null; last_report: SyncReport | null; last_error: string | null;
    progress: SyncProgress; not_synced: NotSynced[]; offline: string[];
}
export interface ActivityItem { at: string; kind: 'uploaded' | 'downloaded' | 'removed' | 'deleted' | 'conflict' | 'linked' | 'unlinked'; path: string; size: number }
export interface LocalFolder { folder: string; files: number; bytes: number }
export interface Link { folder: string; path: string }
export interface Me { device: { id: string; name: string; status: string; kind: string }; user: { id: number; name: string; email: string }; workspace: { id: number; name: string; kind?: string }; role: string }
export interface UiState {
    starting: boolean; configured: boolean; paired: boolean; syncing: boolean; paused: boolean; os: string; mobile: boolean;
    server_url: string | null; device_name: string | null; sync_root: string | null; links: Link[]; excluded: string[];
    default_device_name: string; default_sync_root: string;
    status: EngineStatus | null; me: Me | null; log: { at: string; text: string; ok: boolean }[];
}
export interface Folder { id: number; path: string; access: 'edit' | 'view'; travel: string; mode: 'sync' | 'on_demand' | 'off' }
export interface Browse {
    path: string; can_upload: boolean;
    folders: { name: string; path: string }[];
    files: { name: string; path: string; size: number; version_id: number | null; modified_at: string | null; thumb_url: string | null }[];
}
export interface PendingPairing { user_code: string; name: string; os: string; kind: string; requested_by?: string; created_at?: string }

export interface UpdateInfo { state: '' | 'idle' | 'checking' | 'downloading' | 'ready' | 'none' | 'error'; version: string | null; notes: string | null; last_checked: string | null; error: string | null }
export interface Prefs { version: string; autostart: boolean; updates_available: boolean; updates_note: string | null; update: UpdateInfo }

export interface FolderInfo { exists: boolean; items: number }

export const api = {
    chooseFolder: (start: string | null, title?: string) => invoke<string | null>('choose_folder', { start, title: title ?? null }),
    activity: (limit = 100) => invoke<ActivityItem[]>('activity', { limit }),
    localFolders: () => invoke<LocalFolder[]>('local_folders'),
    linkFolder: (folder: string, path: string) => invoke<void>('link_folder', { folder, path }),
    unlinkFolder: (folder: string) => invoke<void>('unlink_folder', { folder }),
    includeFolder: (folder: string) => invoke<void>('include_folder', { folder }),
    openPath: (path: string) => invoke<void>('open_path', { path }),
    folderInfo: (path: string) => invoke<FolderInfo>('folder_info', { path }),
    moveSyncRoot: (syncRoot: string) => invoke<void>('move_sync_root', { syncRoot }),
    prefs: () => invoke<Prefs>('prefs'),
    setAutostart: (on: boolean) => invoke<void>('set_autostart', { on }),
    checkUpdate: () => invoke<Prefs>('check_update'),
    installUpdate: () => invoke<void>('install_update'),
    state: () => invoke<UiState>('app_state'),
    configure: (serverUrl: string, deviceName: string, syncRoot: string) =>
        invoke<void>('configure', { serverUrl, deviceName, syncRoot }),
    pairStart: () => invoke<{ user_code: string; verification_url: string; expires_in: number; interval: number }>('pair_start'),
    pairPoll: () => invoke<string>('pair_poll'),
    syncNow: () => invoke<SyncReport>('sync_now'),
    setPaused: (paused: boolean) => invoke<void>('set_paused', { paused }),
    folders: () => invoke<Folder[]>('folders'),
    browse: (path: string) => invoke<Browse>('browse', { path }),
    downloadLink: (versionId: number) => invoke<string>('download_link', { versionId }),
    uploadBytes: (folder: string, name: string, bytes: number[]) => invoke<string>('upload_bytes', { folder, name, bytes }),
    pending: () => invoke<PendingPairing[]>('pending_pairings'),
    decide: (code: string, approve: boolean) => invoke<void>('decide_pairing', { code, approve }),
    lookup: (code: string) => invoke<PendingPairing>('lookup_pairing', { code }),
    signOut: () => invoke<void>('sign_out'),
};

export function bytes(n?: number | null): string {
    if (n === null || n === undefined) return '—';
    const u = ['B', 'KB', 'MB', 'GB', 'TB'];
    let i = 0;
    let v = n;
    while (v >= 1000 && i < u.length - 1) { v /= 1000; i++; }
    return `${v >= 10 || i === 0 ? Math.round(v) : v.toFixed(1)} ${u[i]}`;
}

export function ago(iso?: string | null): string {
    if (!iso) return 'never';
    const s = Math.round((Date.now() - new Date(iso).getTime()) / 1000);
    if (s < 45) return 'just now';
    if (s < 3600) return `${Math.round(s / 60)} min ago`;
    if (s < 86400) return `${Math.round(s / 3600)} h ago`;
    return new Date(iso).toLocaleDateString();
}
