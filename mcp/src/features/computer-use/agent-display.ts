import { DriverError, type DisplayInfo, type AppInfo, type Rect } from './driver.ts';
import { parseHelperDisplays, parseHelperWindows } from './helper-wire.ts';
import { readWindowId, type WindowId } from './protocol.ts';
import type { HelperSupervisor } from './supervisor.ts';

type Binding = { app: AppInfo; windowId: WindowId; sessionKey: string; leaseId: string };
const contains = (screen: Rect, frame: Rect | undefined) => frame && frame.width > 0 && frame.height > 0 &&
  frame.x >= screen.x && frame.y >= screen.y && frame.x + frame.width <= screen.x + screen.width &&
  frame.y + frame.height <= screen.y + screen.height;
const refused = (message: string) => new DriverError({ code: 'window_moved', message });

// A helper connection can serve several HTTP sessions. The native socket owner alone
// cannot distinguish them. The MCP workspace owns one display and pins each window.
export class AgentDisplay {
  readonly windows = new Map<WindowId, Binding>();
  readonly peers: Set<AgentDisplay>;
  readonly helper?: HelperSupervisor;
  info?: DisplayInfo;
  pid?: number;

  constructor(peers: Set<AgentDisplay>, helper?: HelperSupervisor) {
    this.peers = peers;
    this.helper = helper;
  }

  register(info: DisplayInfo) {
    this.info = info;
    this.pid = this.helper?.pid;
    this.peers.add(this);
  }

  clear() {
    this.peers.delete(this);
    this.windows.clear();
    this.info = undefined;
    this.pid = undefined;
  }

  owns(id: number) {
    return this.info?.id === id && (!this.helper || (this.helper.running && this.pid === this.helper.pid));
  }

  reserved(frame?: Rect) {
    if (this.info) return true;
    return frame && [...this.peers].some(({ info }) => {
      const b = info?.bounds;
      return b && frame.x < b.x + b.width && frame.x + frame.width > b.x &&
        frame.y < b.y + b.height && frame.y + frame.height > b.y;
    });
  }

  foreign(id: WindowId) {
    return [...this.peers].some(peer => peer !== this && peer.windows.has(id));
  }

  protects(app: string) {
    return [...this.windows.values()].some(w => w.app.id === app);
  }

  binding(app: string, windowId?: WindowId) {
    const matches = [...this.windows.values()].filter(w => w.app.id === app &&
      (windowId === undefined || readWindowId(windowId) === w.windowId));
    return matches.length === 1 ? matches[0] : undefined;
  }

  async screen() {
    if (!this.info || !this.helper || !this.owns(this.info.id)) throw refused('The display helper disconnected.');
    const all = parseHelperDisplays(await this.helper.request('displays', {}, undefined, { expectedPid: this.pid }));
    const live = all.find(d => d.id === this.info?.id && !d.isMain);
    if (!live) throw refused('The agent display disappeared.');
    this.info = live;
    return live;
  }

  async pin(app: AppInfo, key: string, id: WindowId | undefined, frame: Rect | undefined) {
    const screen = await this.screen();
    if (!contains(screen.bounds, frame)) throw refused('Window bounds must fit on your display.');
    const helper = this.helper!;
    const candidates = (await helper.windows({ targetApp: app.id, sessionKey: key }))
      .filter(w => !w.minimized && !w.offSpace && (id === undefined || readWindowId(id) === w.id));
    if (candidates.length !== 1) throw refused('Select one visible window with getApp(app, { windowId }).');
    const windowId = candidates[0]!.id;
    if (this.foreign(windowId)) throw refused('Another session owns this window.');
    const prior = this.binding(app.id, windowId);
    if (prior && this.live(prior)) return prior;
    // Reuse the app's original key for its first window so a prior read by this
    // workspace cannot conflict with its own explicit window lease.
    const sessionKey = prior?.sessionKey ?? (this.protects(app.id) ? key + ':window:' + windowId : key);
    const lease = await helper.startLease({ targetApp: app.id, sessionKey, windowId, expectedPid: this.pid });
    const binding = { app, windowId, sessionKey, leaseId: lease.leaseId };
    this.windows.set(windowId, binding);
    return binding;
  }

  live(binding: Binding) {
    return this.windows.get(binding.windowId) === binding &&
      this.helper?.activeLeases().some(l => l.sessionKey === binding.sessionKey && l.leaseId === binding.leaseId) === true;
  }

  async verify(binding: Binding) {
    if (!this.live(binding)) throw refused('The agent window lease has ended.');
    const screen = await this.screen();
    const windows = parseHelperWindows(await this.helper!.request('windows', { lease_id: binding.leaseId },
      binding.sessionKey, { expectedPid: this.pid }));
    const win = windows.find(w => w.id === binding.windowId && !w.minimized && !w.offSpace);
    if (!win?.bounds || !contains(screen.bounds, win.bounds) || !this.live(binding)) {
      throw refused('The pinned window is no longer on this display.');
    }
    return win.bounds;
  }
}
