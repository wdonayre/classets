import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react';
import { openUrl } from '@tauri-apps/plugin-opener';
import { api, ago, bytes, type ActivityItem, type Browse, type Folder, type LocalFolder, type PendingPairing, type Prefs, type SyncProgress, type UiState } from './api';
import './App.css';

function Mark({ size = 28 }: { size?: number }) {
    return (
        <svg width={size} height={size} viewBox="0 0 64 64" aria-hidden="true">
            <rect width="64" height="64" rx="16" className="mark-tile" />
            <path d="M39.62 20.97A14 14 0 1 0 39.62 43.03" className="mark-c" />
            <circle cx="39.62" cy="20.97" r="5.25" className="mark-dot" />
            <circle cx="39.62" cy="43.03" r="5.25" className="mark-dot" />
        </svg>
    );
}

function Brand() {
    return (
        <header className="brand">
            <Mark />
            <span className="word">Classets</span>
        </header>
    );
}

// ---- Setup + pairing ------------------------------------------------------------------------

function Setup({ s, onDone }: { s: UiState; onDone: () => void }) {
    const [server, setServer] = useState(s.server_url ?? 'http://127.0.0.1:8000');
    const [name, setName] = useState(s.device_name ?? s.default_device_name);
    const [root, setRoot] = useState(s.sync_root ?? s.default_sync_root);
    const [error, setError] = useState('');
    const [busy, setBusy] = useState(false);
    const [items, setItems] = useState(0);

    // Say up front when the chosen folder already has files: they will sync too.
    useEffect(() => {
        if (s.mobile || !root.trim()) return setItems(0);
        let live = true;
        api.folderInfo(root).then((i) => live && setItems(i.items)).catch(() => live && setItems(0));
        return () => { live = false; };
    }, [root, s.mobile]);

    return (
        <div className="center">
            <section className="panel narrow">
                <Brand />
                <div>
                    <div className="eyebrow">Step 1 of 2</div>
                    <h1>Sign in this {s.mobile ? 'phone' : 'device'}</h1>
                    <p className="sub">Your browser opens the Classets sign-in. Your password is never typed into this app.</p>
                </div>
                <form
                    className="stack"
                    onSubmit={async (e) => {
                        e.preventDefault();
                        setBusy(true);
                        setError('');
                        try {
                            await api.configure(server, name, root);
                            onDone();
                        } catch (err) {
                            setError(String(err));
                        } finally {
                            setBusy(false);
                        }
                    }}
                >
                    <label className="lbl" htmlFor="server">Classets server<input id="server" className="inp mono" value={server} onChange={(e) => setServer(e.target.value)} autoCapitalize="off" autoCorrect="off" spellCheck={false} /></label>
                    <label className="lbl" htmlFor="name">Name of this {s.mobile ? 'phone' : 'device'}<input id="name" className="inp" value={name} onChange={(e) => setName(e.target.value)} autoCorrect="off" spellCheck={false} /></label>
                    {!s.mobile && (
                        <div className="stack" style={{ gap: 6 }}>
                            <label className="lbl" htmlFor="root">
                                Sync folder on this computer
                                <span className="row" style={{ gap: 8 }}>
                                    <input id="root" className="inp mono" style={{ flex: 1, minWidth: 0 }} value={root} onChange={(e) => setRoot(e.target.value)} autoCapitalize="off" autoCorrect="off" spellCheck={false} />
                                    <button type="button" className="btn" style={{ height: 38 }} onClick={async () => {
                                        const picked = await api.chooseFolder(root).catch(() => null);
                                        if (picked) setRoot(picked);
                                    }}>Choose…</button>
                                </span>
                            </label>
                            <p className="sup" style={{ margin: 0 }}>
                                {items > 0
                                    ? `This folder already has ${items} ${items === 1 ? 'item' : 'items'}. They will sync to Classets too.`
                                    : 'Any folder works, on any drive. It is made if it isn’t there yet.'}
                            </p>
                        </div>
                    )}
                    {error && <p className="err">{error}</p>}
                    <button className="btn btn-p btn-lg" type="submit" disabled={busy || !server || !name}>Continue</button>
                </form>
            </section>
        </div>
    );
}

function Pair({ s, onPaired, onBack }: { s: UiState; onPaired: () => void; onBack: () => void }) {
    const [code, setCode] = useState<{ user_code: string; verification_url: string; interval: number } | null>(null);
    const [msg, setMsg] = useState('');
    const [loading, setLoading] = useState(true);
    const started = useRef(false);

    const start = useCallback(async () => {
        setMsg('');
        setLoading(true);
        try {
            const c = await api.pairStart();
            setCode(c);
        } catch (e) {
            setMsg(String(e));
        } finally {
            setLoading(false);
        }
    }, []);

    useEffect(() => {
        if (!started.current) {
            started.current = true;
            start();
        }
    }, [start]);

    useEffect(() => {
        if (!code) return;
        const t = setInterval(async () => {
            try {
                const r = await api.pairPoll();
                if (r === 'approved') {
                    clearInterval(t);
                    onPaired();
                } else if (r !== 'pending') {
                    clearInterval(t);
                    setCode(null);
                    setMsg(r === 'denied' ? 'The request was denied.' : 'The code expired.');
                }
            } catch (e) {
                setMsg(String(e));
            }
        }, Math.max(2, code.interval) * 1000);
        return () => clearInterval(t);
    }, [code, onPaired]);

    return (
        <div className="center">
            <section className="panel narrow">
                <Brand />
                <div>
                    <div className="eyebrow">Step 2 of 2</div>
                    <h1>Approve this {s.mobile ? 'phone' : 'device'} on the web</h1>
                    <p className="sub">An owner or admin confirms this code at {s.server_url}/approve.</p>
                </div>
                {code ? (
                    <>
                        <div className="code" aria-label={`Code ${code.user_code}`}>{code.user_code}</div>
                        <p className="sub row"><span className="dot pulse" />Waiting for approval…</p>
                        <button type="button" className="btn btn-p btn-lg" onClick={() => openUrl(code.verification_url)}>Open the approve page</button>
                    </>
                ) : loading ? (
                    <p className="sub row"><span className="dot pulse" />Getting a code…</p>
                ) : (
                    <>
                        {msg && <p className="err">{msg}</p>}
                        <button type="button" className="btn btn-p btn-lg" onClick={start}>Get a new code</button>
                    </>
                )}
                <button type="button" className="btn" onClick={onBack}>Change server or name</button>
                <p className="sup">This {s.mobile ? 'phone' : 'computer'} made its own key. The private half never leaves it.</p>
            </section>
        </div>
    );
}

/** Signing out means pairing again, so it takes a second tap. */
function SignOutButton({ label, onDone }: { label: string; onDone: () => void }) {
    const [armed, setArmed] = useState(false);
    useEffect(() => {
        if (!armed) return;
        const t = setTimeout(() => setArmed(false), 5000);
        return () => clearTimeout(t);
    }, [armed]);
    return (
        <button
            type="button"
            className="btn btn-d"
            onClick={async () => {
                if (!armed) return setArmed(true);
                await api.signOut();
                onDone();
            }}
        >
            {armed ? 'Tap again to sign out. You will need to pair again.' : label}
        </button>
    );
}

/** Shows the sync folder and moves it (with its files) to a folder the person picks. */
function SyncFolderRow({ current, onMoved }: { current: string; onMoved: () => void }) {
    const [target, setTarget] = useState<string | null>(null);
    const [busy, setBusy] = useState(false);
    const [msg, setMsg] = useState('');
    return (
        <div className="list-row" style={{ flexWrap: 'wrap', alignItems: 'flex-start' }}>
            <span className="sub" style={{ width: 140 }}>Sync folder</span>
            <span style={{ flex: 1, minWidth: 0 }}>
                <span className="mono" style={{ wordBreak: 'break-all' }}>{current}</span>
                {target && (
                    <span className="block stack" style={{ gap: 8, marginTop: 8 }}>
                        <span className="sup">Move your synced files to <span className="mono" style={{ wordBreak: 'break-all' }}>{target}</span>? Syncing pauses while they move. Nothing is uploaded or downloaded again.</span>
                        <span className="row" style={{ gap: 8 }}>
                            <button type="button" className="btn btn-p" disabled={busy} onClick={async () => {
                                setBusy(true);
                                setMsg('');
                                try {
                                    await api.moveSyncRoot(target);
                                    setTarget(null);
                                    onMoved();
                                } catch (e) {
                                    setMsg(String(e));
                                } finally {
                                    setBusy(false);
                                }
                            }}>{busy ? 'Moving…' : 'Move files'}</button>
                            <button type="button" className="btn" disabled={busy} onClick={() => { setTarget(null); setMsg(''); }}>Cancel</button>
                        </span>
                    </span>
                )}
                {msg && <span className="err block" style={{ marginTop: 6 }}>{msg}</span>}
            </span>
            {!target && (
                <button type="button" className="btn" onClick={async () => {
                    setMsg('');
                    const picked = await api.chooseFolder(current).catch(() => null);
                    if (picked && picked !== current) setTarget(picked);
                }}>Change…</button>
            )}
        </div>
    );
}

/** Plain words for engine errors a person can act on. */
function friendlyError(e: string): string {
    if (/unauthori[sz]ed/i.test(e)) return 'The server no longer accepts this device. Sign it out under Settings and pair it again.';
    if (/error sending request|connect|dns|timed out/i.test(e)) return "Can't reach the Classets server. Files will sync when it's back.";
    return e;
}

// ---- Desktop ----------------------------------------------------------------------------------

type IconName = 'sync' | 'pause' | 'play' | 'check' | 'alert' | 'up' | 'down' | 'trash' | 'conflict' | 'link' | 'unlink' | 'folder' | 'plus';

/** Lucide-style line icons (24px grid). */
function Icon({ name, size = 16 }: { name: IconName; size?: number }) {
    const paths: Record<IconName, ReactNode> = {
        sync: <><path d="M21 12a9 9 0 0 0-15.5-6.2L3 8" /><path d="M3 3v5h5" /><path d="M3 12a9 9 0 0 0 15.5 6.2L21 16" /><path d="M21 21v-5h-5" /></>,
        pause: <><rect x="6" y="4" width="4" height="16" rx="1" /><rect x="14" y="4" width="4" height="16" rx="1" /></>,
        play: <path d="M7 4.5v15a.5.5 0 0 0 .76.43l12-7.5a.5.5 0 0 0 0-.86l-12-7.5A.5.5 0 0 0 7 4.5z" />,
        check: <path d="M20 6 9 17l-5-5" />,
        alert: <><path d="M12 9v4" /><path d="M12 17h.01" /><path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z" /></>,
        up: <><path d="M12 19V5" /><path d="m5 12 7-7 7 7" /></>,
        down: <><path d="M12 5v14" /><path d="m19 12-7 7-7-7" /></>,
        trash: <><path d="M3 6h18" /><path d="M8 6V4h8v2" /><path d="M19 6l-1 14H6L5 6" /></>,
        conflict: <><path d="M16 3h5v5" /><path d="M8 3H3v5" /><path d="M12 22v-8.3a4 4 0 0 0-1.2-2.9L3 3" /><path d="m15 9 6-6" /></>,
        link: <><path d="M10 13a5 5 0 0 0 7.5.5l3-3a5 5 0 0 0-7-7l-1.7 1.7" /><path d="M14 11a5 5 0 0 0-7.5-.5l-3 3a5 5 0 0 0 7 7l1.7-1.7" /></>,
        unlink: <><path d="m18.8 13.4 1.7-1.7a5 5 0 0 0-7-7l-1.7 1.7" /><path d="m5.2 10.6-1.7 1.7a5 5 0 0 0 7 7l1.7-1.7" /><path d="M8 2v3" /><path d="M2 8h3" /><path d="M16 22v-3" /><path d="M22 16h-3" /></>,
        folder: <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" />,
        plus: <><path d="M12 5v14" /><path d="M5 12h14" /></>,
    };
    return (
        <svg className="icon" width={size} height={size} viewBox="0 0 24 24" fill={name === 'play' ? 'currentColor' : 'none'} stroke="currentColor"
            strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">{paths[name]}</svg>
    );
}

type SyncState = 'syncing' | 'paused' | 'error' | 'ok' | 'off';

function syncState(s: UiState): SyncState {
    if (s.paused) return 'paused';
    if (s.status?.progress.active) return 'syncing';
    if (s.status?.last_error) return 'error';
    return s.syncing ? 'ok' : 'off';
}

function phaseText(p: SyncProgress): string {
    if (p.files_total === 0) return 'Checking for changes…';
    const verb = p.phase === 'uploading' ? 'Uploading' : p.phase === 'downloading' ? 'Downloading' : 'Syncing';
    return `${verb} ${Math.min(p.files_done + 1, p.files_total)} of ${p.files_total} ${p.files_total === 1 ? 'file' : 'files'}`;
}

/** The bar across the top: what sync is doing, with Sync now and Pause / Resume. */
function StatusBar({ s, refresh }: { s: UiState; refresh: () => void }) {
    const [busy, setBusy] = useState(false);
    const st = syncState(s);
    const p = s.status?.progress;
    const title = { syncing: 'Syncing', paused: 'Paused', error: 'Needs attention', ok: 'Up to date', off: 'Not syncing' }[st];
    const line = st === 'syncing' && p ? phaseText(p)
        : st === 'paused' ? 'Nothing uploads or downloads until you resume.'
        : st === 'error' ? friendlyError(s.status?.last_error ?? '')
        : `Last synced ${ago(s.status?.last_sync)}`;
    const icon: IconName = st === 'paused' ? 'pause' : st === 'error' ? 'alert' : st === 'syncing' ? 'sync' : 'check';
    return (
        <div className="topbar" data-state={st}>
            {/* key restarts the pop-in each time the state changes */}
            <span key={st} className="state-icon" aria-hidden="true"><Icon name={icon} size={20} /></span>
            <div className="topbar-text" role="status">
                <div className="topbar-title">{title}</div>
                <div className="sup ellipsis">{line}</div>
            </div>
            <button type="button" className="btn" disabled={busy || s.paused || st === 'syncing'}
                onClick={async () => { setBusy(true); await api.syncNow().catch(() => undefined); setBusy(false); refresh(); }}>
                <span className={st === 'syncing' || busy ? 'spin' : ''}><Icon name="sync" /></span>
                {st === 'syncing' || busy ? 'Syncing…' : 'Sync now'}
            </button>
            <button type="button" className={`btn ${s.paused ? 'btn-p' : ''}`} aria-pressed={s.paused}
                onClick={async () => { await api.setPaused(!s.paused); refresh(); }}>
                <Icon name={s.paused ? 'play' : 'pause'} />
                {s.paused ? 'Resume' : 'Pause'}
            </button>
        </div>
    );
}

function ProgressCard({ p }: { p: SyncProgress }) {
    if (!p.active || p.files_total === 0) return null;
    const max = p.bytes_total > 0 ? p.bytes_total : p.files_total;
    const value = p.bytes_total > 0 ? Math.min(p.bytes_done, p.bytes_total) : p.files_done;
    const name = p.current?.split('/').pop();
    return (
        <div className="card pad stack" style={{ gap: 8 }}>
            <div className="row" style={{ justifyContent: 'space-between' }}>
                <span className="h3" id="sync-progress-label">{phaseText(p)}</span>
                <span className="sup">{p.bytes_total > 0 ? `${bytes(value)} of ${bytes(p.bytes_total)}` : `${p.files_done} done`}</span>
            </div>
            <progress className="bar" max={max} value={value} aria-labelledby="sync-progress-label" />
            {name && <span className="sup ellipsis">{p.phase === 'uploading' ? 'Up' : 'Down'}: {name} <span className="mono">· {p.current}</span></span>}
        </div>
    );
}

function AccountCard({ s }: { s: UiState }) {
    const kind = s.me?.workspace.kind === 'organization' ? 'Organization' : s.me?.workspace.kind === 'personal' ? 'Personal' : null;
    return (
        <div className="card pad row" style={{ alignItems: 'flex-start' }}>
            <span className="avatar" aria-hidden="true">{(s.me?.workspace.name ?? '?').slice(0, 1).toUpperCase()}</span>
            <span style={{ flex: 1, minWidth: 0 }}>
                <span className="row" style={{ gap: 8 }}>
                    <span className="h3 ellipsis">{s.me?.workspace.name ?? 'Your account'}</span>
                    {kind && <span className={`badge ${kind === 'Organization' ? 'b-info' : 'b-mute'}`}>{kind}</span>}
                </span>
                <span className="sup block">Signed in as {s.me?.user.name}{s.me?.user.email ? ` · ${s.me.user.email}` : ''}{s.me?.role ? ` · ${s.me.role}` : ''}</span>
                <span className="sup block">This computer: {s.device_name}</span>
            </span>
            <button type="button" className="btn" onClick={() => s.server_url && openUrl(`${s.server_url}/files`)}>Open web app</button>
        </div>
    );
}

const KIND_LABEL: Record<ActivityItem['kind'], string> = {
    uploaded: 'Uploaded', downloaded: 'Downloaded', removed: 'Removed here', deleted: 'Deleted',
    conflict: 'Kept both copies', linked: 'Folder linked', unlinked: 'Folder unlinked',
};
const KIND_ICON: Record<ActivityItem['kind'], IconName> = {
    uploaded: 'up', downloaded: 'down', removed: 'trash', deleted: 'trash', conflict: 'conflict', linked: 'link', unlinked: 'unlink',
};

function ActivityList({ items, root }: { items: ActivityItem[] | null; root: string | null }) {
    const [filter, setFilter] = useState<'all' | 'up' | 'down' | 'del'>('all');
    const shown = (items ?? []).filter((a) => filter === 'all'
        || (filter === 'up' && a.kind === 'uploaded')
        || (filter === 'down' && a.kind === 'downloaded')
        || (filter === 'del' && (a.kind === 'deleted' || a.kind === 'removed')));
    return (
        <>
            <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'wrap' }}>
                <h2>Activity</h2>
                <div className="chips" role="group" aria-label="Show">
                    {([['all', 'All'], ['up', 'Uploaded'], ['down', 'Downloaded'], ['del', 'Deleted']] as const).map(([k, label]) => (
                        <button key={k} type="button" className={`chip ${filter === k ? 'on' : ''}`} aria-pressed={filter === k} onClick={() => setFilter(k)}>{label}</button>
                    ))}
                </div>
            </div>
            <div className="card list">
                {items === null && <div className="list-row sub">Loading…</div>}
                {items && shown.length === 0 && <div className="list-row sub">{items.length === 0 ? `Nothing yet. Files you put in ${root ?? 'the Classets folder'} sync automatically.` : 'Nothing of that kind yet.'}</div>}
                {shown.slice(0, 100).map((a, i) => {
                    const name = a.path.split('/').pop();
                    const dir = a.path.includes('/') ? a.path.slice(0, a.path.lastIndexOf('/')) : '';
                    return (
                        <div key={`${a.at}-${a.path}-${i}`} className="list-row">
                            <span className={`act-icon k-${a.kind}`}><Icon name={KIND_ICON[a.kind]} /></span>
                            <span style={{ flex: 1, minWidth: 0 }}>
                                <span className="ellipsis">{name}</span>
                                <span className="sup ellipsis">{KIND_LABEL[a.kind]}{dir ? ` · ${dir}` : ''}</span>
                            </span>
                            {a.size > 0 && <span className="sup">{bytes(a.size)}</span>}
                            <span className="sup" style={{ minWidth: 64, textAlign: 'right' }}>{ago(a.at)}</span>
                        </div>
                    );
                })}
            </div>
        </>
    );
}

function StatusPage({ s }: { s: UiState }) {
    const [items, setItems] = useState<ActivityItem[] | null>(null);
    const [here, setHere] = useState<LocalFolder[]>([]);
    const p = s.status?.progress;
    // Activity changes while files move: reload it with every state refresh.
    useEffect(() => {
        api.activity(200).then(setItems).catch(() => setItems([]));
        api.localFolders().then(setHere).catch(() => undefined);
    }, [s]);
    const files = here.reduce((n, f) => n + f.files, 0);
    const size = here.reduce((n, f) => n + f.bytes, 0);
    const notSynced = s.status?.not_synced ?? [];
    const offline = s.status?.offline ?? [];
    return (
        <>
            {p && <ProgressCard p={p} />}
            <AccountCard s={s} />
            <div className="stats">
                <div className="card pad"><div className="stat">{files.toLocaleString()}</div><div className="sup">files on this computer</div></div>
                <div className="card pad"><div className="stat">{bytes(size)}</div><div className="sup">synced here</div></div>
                <div className="card pad"><div className="stat">{here.length}</div><div className="sup">{here.length === 1 ? 'folder' : 'folders'}</div></div>
            </div>
            {offline.length > 0 && (
                <p className="warn-line"><Icon name="alert" /> {offline.join(', ')} {offline.length === 1 ? 'is' : 'are'} on a drive that isn't connected. {offline.length === 1 ? 'It syncs' : 'They sync'} again when it is. Nothing is deleted meanwhile.</p>
            )}
            {notSynced.length > 0 && (
                <>
                    <h2>Not syncing</h2>
                    <div className="card list">
                        {notSynced.map((n) => (
                            <div key={n.path} className="list-row">
                                <span className="act-icon k-problem"><Icon name="alert" /></span>
                                <span style={{ flex: 1, minWidth: 0 }}>
                                    <span className="ellipsis">{n.path}</span>
                                    <span className="sup block">{n.reason}</span>
                                </span>
                            </div>
                        ))}
                    </div>
                </>
            )}
            <ActivityList items={items} root={s.sync_root} />
            {s.log.length > 0 && (
                <details className="card msgs">
                    <summary>App messages ({s.log.length})</summary>
                    <div className="list">
                        {s.log.map((l, i) => (
                            <div key={i} className="list-row">
                                <span className={`dot ${l.ok ? 'ok' : 'err'}`} />
                                <span style={{ flex: 1 }}>{l.text}</span>
                                <span className="sup">{ago(l.at)}</span>
                            </div>
                        ))}
                    </div>
                </details>
            )}
        </>
    );
}

/** Picks a folder anywhere on this computer and links it as a top-level Classets folder. */
function AddFolder({ server, onDone }: { server: Folder[]; onDone: () => void }) {
    const [path, setPath] = useState<string | null>(null);
    const [name, setName] = useState('');
    const [items, setItems] = useState(0);
    const [busy, setBusy] = useState(false);
    const [msg, setMsg] = useState('');
    const existing = server.some((f) => f.path === name.trim());

    const pick = async () => {
        setMsg('');
        const picked = await api.chooseFolder(null, 'Choose a folder to sync with Classets').catch(() => null);
        if (!picked) return;
        setPath(picked);
        setName(picked.split(/[\\/]/).filter(Boolean).pop() ?? '');
        api.folderInfo(picked).then((i) => setItems(i.items)).catch(() => setItems(0));
    };

    if (!path) {
        return <button type="button" className="btn btn-p" onClick={pick}><Icon name="plus" />Add a folder…</button>;
    }
    return (
        <form className="card pad stack" onSubmit={async (e) => {
            e.preventDefault();
            setBusy(true); setMsg('');
            try { await api.linkFolder(name, path); setPath(null); onDone(); }
            catch (x) { setMsg(String(x)); }
            finally { setBusy(false); }
        }}>
            <div>
                <div className="h3">Sync this folder</div>
                <div className="mono sup" style={{ wordBreak: 'break-all' }}>{path}</div>
            </div>
            <label className="lbl" htmlFor="link-name">Name in Classets
                <input id="link-name" className="inp" value={name} onChange={(e) => setName(e.target.value)} autoCorrect="off" spellCheck={false} />
            </label>
            <p className="sup">
                {existing
                    ? `Joins your existing “${name.trim()}” folder: its files download here${items > 0 ? `, and the ${items} ${items === 1 ? 'item' : 'items'} already here upload to it` : ''}. When both have a file with the same name, both copies are kept.`
                    : `Becomes a new top-level folder in Classets${items > 0 ? ` and its ${items} ${items === 1 ? 'item' : 'items'} upload` : ''}. Files stay where they are on this computer.`}
            </p>
            {msg && <p className="err">{msg}</p>}
            <div className="row" style={{ gap: 8 }}>
                <button type="submit" className="btn btn-p" disabled={busy || !name.trim()}>{busy ? 'Linking…' : 'Sync this folder'}</button>
                <button type="button" className="btn" disabled={busy} onClick={pick}>Pick another…</button>
                <button type="button" className="btn" disabled={busy} onClick={() => { setPath(null); setMsg(''); }}>Cancel</button>
            </div>
        </form>
    );
}

function FoldersPage({ s, refresh }: { s: UiState; refresh: () => void }) {
    const [server, setServer] = useState<Folder[] | null>(null);
    const [here, setHere] = useState<LocalFolder[]>([]);
    const [msg, setMsg] = useState('');
    const [busy, setBusy] = useState('');
    const load = useCallback(() => {
        api.folders().then(setServer).catch((e) => { setServer([]); setMsg(String(e)); });
        api.localFolders().then(setHere).catch(() => undefined);
    }, []);
    // Reload after every pass, so new folders and counts show up.
    useEffect(load, [load, s.status?.last_sync, s.links.length, s.excluded.length]);
    const sep = s.os === 'windows' ? '\\' : '/';

    const tops = new Map<string, Folder | null>();
    (server ?? []).filter((f) => !f.path.includes('/')).forEach((f) => tops.set(f.path, f));
    s.links.forEach((l) => { if (!tops.has(l.folder)) tops.set(l.folder, null); }); // new, not uploaded yet
    const nested = (server ?? []).filter((f) => f.path.includes('/')).length;

    const act = async (key: string, run: () => Promise<void>) => {
        setBusy(key); setMsg('');
        try { await run(); refresh(); load(); } catch (e) { setMsg(String(e)); } finally { setBusy(''); }
    };

    return (
        <>
            <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'wrap' }}>
                <div>
                    <h1>Folders</h1>
                    <p className="sub">Each Classets folder syncs into <span className="mono">{s.sync_root}</span>, or to any folder you link on this computer.</p>
                </div>
            </div>
            <AddFolder server={server ?? []} onDone={() => { refresh(); load(); }} />
            {msg && <p className="err">{msg}</p>}
            <div className="card list">
                {server === null && <div className="list-row sub">Loading…</div>}
                {server && tops.size === 0 && <div className="list-row sub">No folders are shared with this device yet.</div>}
                {[...tops.entries()].map(([name, f]) => {
                    const link = s.links.find((l) => l.folder === name);
                    const excluded = s.excluded.includes(name);
                    const off = f && f.mode !== 'sync';
                    const where = link ? link.path : `${s.sync_root}${sep}${name}`;
                    const count = here.find((h) => h.folder === name);
                    const offline = (s.status?.offline ?? []).includes(name);
                    return (
                        <div key={name} className="list-row" style={{ flexWrap: 'wrap', alignItems: 'flex-start' }}>
                            <span className="act-icon"><Icon name={link ? 'link' : 'folder'} /></span>
                            <span style={{ flex: '1 1 220px', minWidth: 0 }}>
                                <span className="row" style={{ gap: 6 }}>
                                    <span className="h3 ellipsis">{name}</span>
                                    {f?.access === 'view' && <span className="badge b-mute">View only</span>}
                                    {!f && <span className="badge b-info">New</span>}
                                    {offline && <span className="badge b-warn">Drive not connected</span>}
                                </span>
                                <span className="sup block mono" style={{ wordBreak: 'break-all' }}>
                                    {off ? "Doesn't sync to this device (set on the web)" : excluded ? 'Not on this computer' : where}
                                </span>
                                {!off && !excluded && <span className="sup block">{count ? `${count.files.toLocaleString()} ${count.files === 1 ? 'file' : 'files'} · ${bytes(count.bytes)}` : 'No files yet'}</span>}
                            </span>
                            <span className="row" style={{ gap: 6 }}>
                                {!off && !excluded && !offline && <button type="button" className="btn" onClick={() => api.openPath(where).catch((e) => setMsg(String(e)))}>Open</button>}
                                {link && <button type="button" className="btn" disabled={!!busy} onClick={() => act(name, () => api.unlinkFolder(name))}>{busy === name ? 'Stopping…' : 'Stop syncing here'}</button>}
                                {excluded && <button type="button" className="btn" disabled={!!busy} onClick={() => act(name, () => api.includeFolder(name))}>{busy === name ? 'Starting…' : 'Sync here again'}</button>}
                                {!link && !excluded && !off && (
                                    <button type="button" className="btn" disabled={!!busy} title="Keep this folder somewhere else on this computer, such as another drive"
                                        onClick={() => act(name, async () => {
                                            const to = await api.chooseFolder(where, `Choose where “${name}” should live`);
                                            if (to) await api.linkFolder(name, to);
                                        })}>{busy === name ? 'Moving…' : 'Move…'}</button>
                                )}
                            </span>
                        </div>
                    );
                })}
            </div>
            <p className="sup">
                Stop syncing here keeps the files on this computer and in Classets; they just stop syncing.
                Move… puts a folder anywhere else, like another drive: its files move there, nothing uploads again.
                {nested > 0 ? ` Subfolders (${nested}) follow their top-level folder.` : ''} Sync rules for each folder are set on the web, under Devices.
            </p>
        </>
    );
}

function useDesktopPrefs() {
    const [prefs, setPrefs] = useState<Prefs | null>(null);
    const load = () => api.prefs().then(setPrefs).catch(() => undefined);
    useEffect(() => {
        load();
        const t = setInterval(load, 15000);
        return () => clearInterval(t);
    }, []);
    return [prefs, setPrefs, load] as const;
}

function UpdateBanner({ prefs }: { prefs: Prefs | null }) {
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState('');
    if (prefs?.update.state !== 'ready') return null;
    return (
        <div className="card row hero" role="status">
            <span className="dot big pulse" />
            <div style={{ flex: 1 }}>
                <h2>Classets {prefs.update.version} is ready</h2>
                <div className="sup">Restarting takes a few seconds. Syncing picks up where it left off.</div>
                {error && <p className="err">{error}</p>}
            </div>
            <button type="button" className="btn btn-p" disabled={busy} onClick={async () => { setBusy(true); setError(''); await api.installUpdate().catch((e) => setError(String(e))); setBusy(false); }}>
                {busy ? 'Restarting…' : 'Restart now'}
            </button>
        </div>
    );
}

function AppPrefs({ os, prefs, setPrefs, reload }: { os: string; prefs: Prefs | null; setPrefs: (p: Prefs) => void; reload: () => void }) {
    const [checking, setChecking] = useState(false);
    const [error, setError] = useState('');
    if (!prefs) return null;
    const u = prefs.update;
    const updateLine = u.state === 'checking' ? 'Checking…'
        : u.state === 'downloading' ? `Downloading ${u.version}…`
        : u.state === 'ready' ? `${u.version} is downloaded and ready`
        : u.state === 'none' ? `Up to date · checked ${ago(u.last_checked)}`
        : u.state === 'error' ? (u.error ?? 'Last check failed')
        : 'Checks every 6 hours';
    return (
        <>
            <h2>This computer</h2>
            <div className="card list">
                <label className="list-row" style={{ cursor: 'pointer' }}>
                    <span style={{ flex: 1 }}>
                        <span className="h3 block">Start Classets when you sign in</span>
                        <span className="sup block">Opens in the {os === 'macos' ? 'menu bar' : 'tray'}, so syncing carries on without the window.</span>
                    </span>
                    <input type="checkbox" role="switch" className="switch" checked={prefs.autostart}
                        onChange={async (e) => {
                            const on = e.currentTarget.checked;
                            setError('');
                            try { await api.setAutostart(on); } catch (x) { setError(String(x)); }
                            reload();
                        }} />
                </label>
            </div>
            <h2>Updates</h2>
            <div className="card list">
                <div className="list-row">
                    <span style={{ flex: 1 }}>
                        <span className="h3 block">Classets {prefs.version}</span>
                        <span className="sup block">{prefs.updates_available ? updateLine : prefs.updates_note}</span>
                    </span>
                    {prefs.updates_available && u.state !== 'ready' && (
                        <button type="button" className="btn" disabled={checking || u.state === 'checking' || u.state === 'downloading'}
                            onClick={async () => {
                                setChecking(true); setError('');
                                try { setPrefs(await api.checkUpdate()); } catch (x) { setError(String(x)); reload(); }
                                setChecking(false);
                            }}>
                            {checking ? 'Checking…' : 'Check now'}
                        </button>
                    )}
                </div>
                {prefs.updates_available && <div className="list-row sup">New versions download in the background and are checked against Classets' signature before they install.</div>}
            </div>
            {error && <p className="err">{error}</p>}
        </>
    );
}

function Desktop({ s, refresh }: { s: UiState; refresh: () => void }) {
    const [tab, setTab] = useState<'status' | 'folders' | 'settings'>('status');
    const [prefs, setPrefs, reloadPrefs] = useDesktopPrefs();
    const st = syncState(s);

    return (
        <div className="shell">
            <nav className="side" aria-label="App">
                <Brand />
                {(['status', 'folders', 'settings'] as const).map((t) => (
                    <button key={t} type="button" className={`nav ${tab === t ? 'on' : ''}`} aria-current={tab === t ? 'page' : undefined} onClick={() => setTab(t)}>
                        {t === 'status' ? 'Status' : t === 'folders' ? 'Folders' : 'Settings'}
                    </button>
                ))}
                <div className="card side-card">
                    <div className="row" style={{ gap: 6 }}>
                        <span className={`dot ${st === 'syncing' ? 'pulse' : st === 'paused' ? 'warn' : st === 'error' ? 'err' : 'ok'}`} />
                        <span className="h3 ellipsis">{s.me?.workspace.name ?? s.device_name}</span>
                    </div>
                    <div className="sup">{s.me?.workspace.kind === 'organization' ? 'Organization' : 'Personal'} · {s.me?.user.name}</div>
                </div>
            </nav>
            <main className="panel grow">
                <StatusBar s={s} refresh={refresh} />
                <UpdateBanner prefs={prefs} />
                {tab === 'status' && <StatusPage s={s} />}
                {tab === 'folders' && <FoldersPage s={s} refresh={refresh} />}
                {tab === 'settings' && (
                    <>
                        <h1>Settings</h1>
                        <div className="card list">
                            <div className="list-row"><span className="sub" style={{ width: 140 }}>Server</span><span className="mono">{s.server_url}</span></div>
                            <div className="list-row"><span className="sub" style={{ width: 140 }}>Device name</span><span>{s.device_name}</span></div>
                            <SyncFolderRow current={s.sync_root ?? ''} onMoved={refresh} />
                            <div className="list-row"><span className="sub" style={{ width: 140 }}>Device ID</span><span className="mono">{s.status?.device_id}</span></div>
                        </div>
                        <AppPrefs os={s.os} prefs={prefs} setPrefs={setPrefs} reload={reloadPrefs} />
                        <p className="sup">Closing the window keeps Classets syncing in the tray. Use the tray menu to quit.</p>
                        <SignOutButton label="Sign this device out" onDone={refresh} />
                    </>
                )}
            </main>
        </div>
    );
}

// ---- Mobile companion ------------------------------------------------------------------------------

function Mobile({ s, refresh }: { s: UiState; refresh: () => void }) {
    const [tab, setTab] = useState<'files' | 'approve' | 'account'>('files');
    const [path, setPath] = useState('');
    const [data, setData] = useState<Browse | null>(null);
    const [pending, setPending] = useState<PendingPairing[]>([]);
    const [typed, setTyped] = useState('');
    const [found, setFound] = useState<PendingPairing | null>(null);
    const [codeMsg, setCodeMsg] = useState('');
    const [msg, setMsg] = useState('');
    const input = useRef<HTMLInputElement>(null);
    const canApprove = s.me?.role === 'owner' || s.me?.role === 'admin';

    const load = useCallback(async (p: string) => {
        setMsg('');
        try {
            setData(await api.browse(p));
        } catch (e) {
            setMsg(String(e));
        }
    }, []);

    useEffect(() => {
        if (tab === 'files') load(path);
        if (tab === 'approve') api.pending().then(setPending).catch((e) => setMsg(String(e)));
    }, [tab, path, load]);

    async function upload(files: FileList) {
        for (const f of Array.from(files)) {
            setMsg(`Uploading ${f.name}…`);
            try {
                const buf = new Uint8Array(await f.arrayBuffer());
                await api.uploadBytes(path, f.name, Array.from(buf));
            } catch (e) {
                setMsg(String(e));
                return;
            }
        }
        setMsg('Uploaded.');
        load(path);
    }

    const parent = path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : '';

    return (
        <div className="mobile">
            <header className="mtop">
                <Mark size={24} />
                <span className="word">Classets</span>
                <span className="sup" style={{ marginLeft: 'auto' }}>{s.me?.workspace.name}</span>
            </header>
            <main className="mmain">
                {msg && <p className={msg.startsWith('Upload') && !msg.includes('rror') ? 'sub' : 'err'}>{msg}</p>}
                {tab === 'files' && (
                    <>
                        <div className="row">
                            {path && <button type="button" className="btn" onClick={() => setPath(parent)}>Back</button>}
                            <h1 style={{ flex: 1, minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis' }}>{path ? path.split('/').pop() : 'All files'}</h1>
                            {data?.can_upload && (
                                <>
                                    <input ref={input} type="file" multiple hidden accept="*/*" onChange={(e) => e.target.files && upload(e.target.files)} />
                                    <button type="button" className="btn btn-p" onClick={() => input.current?.click()}>Upload</button>
                                </>
                            )}
                        </div>
                        <div className="card list">
                            {data?.folders.map((f) => (
                                <button key={f.path} type="button" className="list-row tap" onClick={() => setPath(f.path)}>
                                    <span className="ficon" aria-hidden="true">
                                        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" /></svg>
                                    </span>
                                    <span style={{ flex: 1, textAlign: 'left' }}>{f.name}</span>
                                </button>
                            ))}
                            {data?.files.map((f) => (
                                <button
                                    key={f.path}
                                    type="button"
                                    className="list-row tap"
                                    onClick={async () => f.version_id && openUrl(await api.downloadLink(f.version_id))}
                                >
                                    {f.thumb_url ? <img className="thumb" src={f.thumb_url} alt="" /> : <span className="ficon mono">{f.name.split('.').pop()?.slice(0, 4).toUpperCase()}</span>}
                                    <span style={{ flex: 1, textAlign: 'left', minWidth: 0 }}>
                                        <span className="h3 ellipsis">{f.name}</span>
                                        <span className="sup block">{bytes(f.size)} · {ago(f.modified_at)}</span>
                                    </span>
                                </button>
                            ))}
                            {data && data.folders.length === 0 && data.files.length === 0 && <div className="list-row sub">Nothing here yet.</div>}
                        </div>
                    </>
                )}
                {tab === 'approve' && (
                    <>
                        <h1>Devices waiting</h1>
                        {!canApprove && <p className="sub">Only owners and admins can approve devices.</p>}
                        <div className="card list">
                            {pending.length === 0 && <div className="list-row sub">No devices are waiting for approval.</div>}
                            {pending.map((p) => (
                                <div key={p.user_code} className="list-row" style={{ flexWrap: 'wrap' }}>
                                    <span style={{ flex: '1 1 160px' }}>
                                        <span className="h3">{p.name}</span>
                                        <span className="sup block">{p.requested_by} · code <span className="mono">{p.user_code}</span></span>
                                    </span>
                                    <button type="button" className="btn btn-p" onClick={async () => { await api.decide(p.user_code, true); setPending(await api.pending()); }}>Approve</button>
                                    <button type="button" className="btn" onClick={async () => { await api.decide(p.user_code, false); setPending(await api.pending()); }}>Deny</button>
                                </div>
                            ))}
                        </div>
                        <p className="sup">Devices that members ask for show up here.</p>
                        {canApprove && (
                            <>
                                <h2>Approve a code</h2>
                                <p className="sub">Type the code a new device is showing. Only approve if that device is in front of you.</p>
                                {!found ? (
                                    <form
                                        className="row"
                                        onSubmit={async (e) => {
                                            e.preventDefault();
                                            setCodeMsg('');
                                            try {
                                                setFound(await api.lookup(typed.trim()));
                                            } catch {
                                                setCodeMsg('No device is waiting with that code. Check it, or get a new one on the device.');
                                            }
                                        }}
                                    >
                                        <input className="inp mono" style={{ flex: 1, textTransform: 'uppercase' }} placeholder="KQ7M-4TZP" value={typed}
                                            onChange={(e) => setTyped(e.target.value)} autoCapitalize="characters" autoCorrect="off" spellCheck={false} aria-label="Code on the device" />
                                        <button type="submit" className="btn btn-p" disabled={typed.trim().length < 8}>Check</button>
                                    </form>
                                ) : (
                                    <div className="card list">
                                        <div className="list-row" style={{ flexWrap: 'wrap' }}>
                                            <span style={{ flex: '1 1 160px' }}>
                                                <span className="h3">{found.name}</span>
                                                <span className="sup block">{found.os} · code <span className="mono">{found.user_code}</span></span>
                                            </span>
                                            <button type="button" className="btn btn-p" onClick={async () => {
                                                try { await api.decide(found.user_code, true); setCodeMsg(`${found.name} is approved.`); }
                                                catch (e) { setCodeMsg(String(e)); }
                                                setFound(null); setTyped('');
                                            }}>Approve</button>
                                            <button type="button" className="btn" onClick={async () => {
                                                await api.decide(found.user_code, false).catch(() => undefined);
                                                setCodeMsg(`${found.name} was denied.`); setFound(null); setTyped('');
                                            }}>Deny</button>
                                        </div>
                                    </div>
                                )}
                                {codeMsg && <p className="sub">{codeMsg}</p>}
                            </>
                        )}
                    </>
                )}
                {tab === 'account' && (
                    <>
                        <h1>Account</h1>
                        <div className="card list">
                            <div className="list-row"><span className="sub" style={{ width: 110 }}>Signed in as</span><span>{s.me?.user.name}</span></div>
                            <div className="list-row"><span className="sub" style={{ width: 110 }}>Workspace</span><span>{s.me?.workspace.name}</span></div>
                            <div className="list-row"><span className="sub" style={{ width: 110 }}>This phone</span><span>{s.device_name}</span></div>
                            <div className="list-row"><span className="sub" style={{ width: 110 }}>Server</span><span className="mono ellipsis">{s.server_url}</span></div>
                        </div>
                        <button type="button" className="btn" onClick={() => s.server_url && openUrl(`${s.server_url}/files`)}>Open the web app</button>
                        <SignOutButton label="Sign this phone out" onDone={refresh} />
                    </>
                )}
            </main>
            <nav className="mtabs" aria-label="Sections">
                {(['files', 'approve', 'account'] as const).map((t) => (
                    <button key={t} type="button" className={tab === t ? 'on' : ''} onClick={() => setTab(t)}>
                        {t === 'files' ? 'Files' : t === 'approve' ? 'Approvals' : 'Account'}
                    </button>
                ))}
            </nav>
        </div>
    );
}

// ---- Root -----------------------------------------------------------------------------------------

export default function App() {
    const [s, setS] = useState<UiState | null>(null);
    const [editing, setEditing] = useState(false);

    const refresh = useCallback(() => {
        api.state().then(setS).catch(() => undefined);
    }, []);

    // Poll faster while files move, so the progress bar keeps up.
    const active = !!s?.status?.progress.active;
    useEffect(() => {
        refresh();
        const t = setInterval(refresh, active ? 700 : 2000);
        return () => clearInterval(t);
    }, [refresh, active]);

    if (!s) return <div className="center sub">Starting…</div>;
    if (s.starting) {
        return (
            <div className="center">
                <section className="panel narrow">
                    <Brand />
                    <p className="sub row"><span className="dot pulse" />Opening this {s.mobile ? 'phone' : 'device'}'s saved key…</p>
                    <p className="sup">If your computer asks, allow Classets to use its saved item in the keychain.</p>
                </section>
            </div>
        );
    }
    if (!s.configured || editing) return <Setup s={s} onDone={() => { setEditing(false); refresh(); }} />;
    if (!s.paired) return <Pair s={s} onPaired={refresh} onBack={() => setEditing(true)} />;
    return s.mobile ? <Mobile s={s} refresh={refresh} /> : <Desktop s={s} refresh={refresh} />;
}
