// The screen. It draws the snapshot the native side sends and reports clicks.
// Everything from the network is set as text, never as HTML.

type Pairing = {
  incoming: boolean;
  stage: "connecting" | "waiting" | "asking" | "accepted" | "confirming";
  code: string;
  confirmed: boolean;
  keyChanged: boolean;
};

type Peer = {
  id: string;
  name: string;
  computer: string;
  online: boolean;
  friend: boolean;
  connected: boolean;
  keyChanged: boolean;
  pairing: Pairing | null;
  note: string | null;
};

type Transfer = {
  id: string;
  peer: string;
  peerName: string;
  peerComputer: string;
  incoming: boolean;
  title: string;
  count: number;
  total: number;
  risky: number;
  status: "asking" | "offered" | "active" | "finishing" | "done" | "declined" | "cancelled" | "failed" | "interrupted";
  done: number;
  speed: number;
  eta: number | null;
  current: string;
  error: string | null;
  free: number;
  fits: boolean;
  photos: number[];
};

type Snapshot = {
  name: string;
  computer: string;
  visible: boolean;
  online: boolean;
  dragging: boolean;
  peers: Peer[];
  blocked: { id: string; name: string; computer: string }[];
  transfers: Transfer[];
};

type FileRow = { path: string; size: number; risky: boolean };

declare global {
  interface Window {
    __TAURI__: {
      core: { invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> };
      event: { listen<T>(name: string, handler: (event: { payload: T }) => void): Promise<() => void> };
    };
  }
}

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

let state: Snapshot | null = null;
let selected: string | null = null;
let renaming = false;
let shownDialog = "";
// Android shows one screen at a time: the friends list, or one friend's screen.
let isAndroid = false;
let view: "list" | "friend" = "list";
// Files handed to Beside from Android's Share menu, waiting for a friend.
let sharedCount = 0;
const fileLists = new Map<string, FileRow[] | null>();
const thumbs = new Map<string, string>();

// ---------------------------------------------------------------- building

type Child = Node | string | false | null | undefined;

function h(tag: string, attrs: Record<string, string | boolean | undefined> = {}, ...children: Child[]): HTMLElement {
  const el = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value === false || value === undefined) continue;
    el.setAttribute(key, value === true ? "" : value);
  }
  for (const child of children) if (child !== false && child !== null && child !== undefined) el.append(child);
  return el;
}

/** Updates the page in place, so focus, scrolling and typing survive a redraw. */
function patch(current: Node, next: Node): void {
  if (current instanceof Element && next instanceof Element) {
    for (const { name } of [...current.attributes]) if (!next.hasAttribute(name)) current.removeAttribute(name);
    for (const { name, value } of [...next.attributes])
      if (current.getAttribute(name) !== value) current.setAttribute(name, value);
  } else if (current.nodeValue !== next.nodeValue) {
    current.nodeValue = next.nodeValue;
  }
  const have = [...current.childNodes];
  const want = [...next.childNodes];
  want.forEach((node, i) => {
    const old = have[i];
    if (!old) current.appendChild(node);
    else if (sameKind(old, node)) patch(old, node);
    else current.replaceChild(node, old);
  });
  for (const extra of have.slice(want.length)) current.removeChild(extra);
}

function sameKind(a: Node, b: Node): boolean {
  if (a.nodeName !== b.nodeName) return false;
  if (!(a instanceof Element) || !(b instanceof Element)) return true;
  return a.getAttribute("data-key") === b.getAttribute("data-key");
}

function button(label: string, act: string, id = "", kind = "", extra: Record<string, string | boolean> = {}) {
  return h("button", { type: "button", class: kind, "data-act": act, "data-id": id, ...extra }, label);
}

// ---------------------------------------------------------------- words

function size(bytes: number): string {
  if (bytes < 1024) return `${bytes} bytes`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1024;
    unit++;
  }
  return `${value.toFixed(value < 10 ? 2 : value < 100 ? 1 : 0)} ${units[unit]}`;
}

function timeLeft(seconds: number): string {
  if (seconds < 5) return "a few seconds left";
  if (seconds < 90) return `${Math.round(seconds)} seconds left`;
  if (seconds < 5400) return `${Math.round(seconds / 60)} minutes left`;
  return `${(seconds / 3600).toFixed(1)} hours left`;
}

function fileType(path: string): string {
  const name = path.slice(path.lastIndexOf("/") + 1);
  const dot = name.lastIndexOf(".");
  return dot > 0 ? `${name.slice(dot + 1).toUpperCase().slice(0, 8)} file` : "File";
}

const colour = (id: string) => `c${(parseInt(id.slice(0, 4), 16) || 0) % 6}`;

const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

// ---------------------------------------------------------------- sidebar

function peerRow(p: Peer): HTMLElement {
  const status = p.connected
    ? "Connected"
    : p.pairing
      ? "Connecting"
      : !p.online
        ? "Not nearby"
        : p.keyChanged
          ? "Key changed"
          : p.friend
            ? "Friend"
            : "Nearby";
  return h(
    "li",
    { "data-key": p.id },
    h(
      "button",
      {
        type: "button",
        class: `peer ${colour(p.id)}${p.online ? "" : " away"}`,
        "data-act": "select",
        "data-id": p.id,
        "aria-current": p.id === selected ? "true" : undefined,
      },
      h("span", { class: "mini" }, [...p.name][0]?.toUpperCase() ?? "?"),
      h("span", { class: "who" }, h("strong", {}, p.name), h("small", {}, p.computer)),
      h("span", { class: `tag${p.connected ? " on" : p.keyChanged ? " warn" : ""}` }, status),
    ),
  );
}

function sidebar(s: Snapshot): HTMLElement {
  const me = renaming
    ? h(
        "form",
        { class: "rename", "data-form": "name" },
        h("input", { name: "name", value: s.name, maxlength: "32", "aria-label": "Your name", id: "name-input" }),
        h("button", { type: "submit" }, "Save"),
      )
    : h(
        "div",
        { class: "me" },
        h("div", {}, h("strong", {}, s.name), h("small", {}, `You, on ${s.computer}`)),
        button("Rename", "rename", "", "link"),
      );

  return h(
    "aside",
    {},
    h("h1", {}, "Beside"),
    s.peers.length
      ? h("ul", { class: "peers" }, ...s.peers.map(peerRow))
      : h("p", { class: "quiet" }, "Friends show up here by themselves."),
    s.blocked.length
      ? h(
          "details",
          { class: "blocked", "data-key": "blocked" },
          h("summary", {}, `Blocked (${s.blocked.length})`),
          ...s.blocked.map((b) =>
            h("div", {}, h("span", {}, `${b.name} (${b.computer})`), button("Unblock", "unblock", b.id, "link")),
          ),
        )
      : false,
    h(
      "footer",
      {},
      me,
      h(
        "button",
        { type: "button", class: "switch", role: "switch", "aria-checked": String(s.visible), "data-act": "visible" },
        h("span", { class: "knob" }),
        "Visible on this network",
      ),
    ),
  );
}

// ---------------------------------------------------------------- the friend's machine

function codeBlock(code: string): HTMLElement {
  return h("p", { class: "code", "aria-label": `Code ${[...code.replace(" ", "")].join(" ")}` }, code);
}

function screenContents(s: Snapshot, p: Peer): Child[] {
  const title = [h("h2", {}, p.name), h("p", { class: "computer" }, p.computer)];
  const pair = p.pairing;
  if (p.connected) {
    return [
      ...title,
      h(
        "p",
        { class: "say" },
        isAndroid
          ? "Send files, photos or a folder with the buttons"
          : s.dragging
            ? `Let go to send to ${p.name}`
            : "Drop files or folders here",
      ),
      h(
        "div",
        { class: "row" },
        button("Send files", "files", p.id, "primary"),
        button("Send photos", "photos", p.id),
        button("Send a folder", "folder", p.id),
      ),
      isAndroid && sharedCount > 0
        ? h(
            "div",
            { class: "row" },
            button(`Send the ${plural(sharedCount, "shared file")} to ${p.name}`, "send_shared", p.id, "primary"),
          )
        : false,
    ];
  }
  if (pair?.stage === "connecting") {
    return [...title, h("p", { class: "say" }, `Reaching ${p.name}…`), button("Cancel", "disconnect", p.id)];
  }
  if (pair && !pair.incoming) {
    const accepted = pair.stage === "accepted";
    return [
      ...title,
      h(
        "p",
        { class: "say" },
        accepted
          ? `${p.name} accepted. Is this the code on their screen?`
          : pair.confirmed
            ? `Waiting for ${p.name} to accept`
            : `Waiting for ${p.name}. Check they see this code.`,
      ),
      codeBlock(pair.code),
      h(
        "div",
        { class: "row" },
        !pair.confirmed && button("Codes match", "confirm", p.id, "primary"),
        button(accepted ? "They're different" : "Cancel", "reject", p.id),
      ),
    ];
  }
  if (pair?.stage === "confirming") {
    return [...title, h("p", { class: "say" }, `Waiting for ${p.name} to confirm the code`), codeBlock(pair.code)];
  }
  if (pair) return [...title, h("p", { class: "say" }, `${p.name} is asking to connect`)];
  return [
    ...title,
    p.note ? h("p", { class: "say" }, p.note) : false,
    p.keyChanged
      ? h("p", { class: "alert" }, "Their key is not the one you remember. Connect only if you know why.")
      : false,
    p.online
      ? button(p.keyChanged ? "Pair again" : "Connect", "connect", p.id, "primary big")
      : h("p", { class: "say" }, "Not nearby right now"),
  ];
}

function transferCard(t: Transfer): HTMLElement {
  const way = t.incoming ? `From ${t.peerName}` : `To ${t.peerName}`;
  const percent = t.total ? Math.min(100, (t.done / t.total) * 100) : t.status === "done" ? 100 : 0;
  const moving = t.status === "active" || t.status === "finishing";
  const line: Record<Transfer["status"], string> = {
    asking: `Waiting for you · ${size(t.total)}`,
    offered: `Waiting for ${t.peerName} to accept · ${size(t.total)}`,
    active: `${size(t.done)} of ${size(t.total)}${t.speed ? ` · ${size(t.speed)}/s` : ""}${t.eta !== null ? ` · ${timeLeft(t.eta)}` : ""}`,
    finishing: "Checking the files arrived intact…",
    done: `${t.incoming ? "Received" : "Sent"} · ${size(t.total)}`,
    declined: t.incoming ? "You declined" : `${t.peerName} declined`,
    cancelled: t.error ?? "Cancelled",
    failed: t.error ?? "That didn't work",
    interrupted: "Paused: connection lost. Connect again to continue.",
  };
  const open = ["asking", "offered", "active", "finishing", "interrupted"].includes(t.status);

  return h(
    "li",
    { class: `transfer ${t.status}`, "data-key": t.id },
    h("div", { class: "head" }, h("strong", {}, t.title), h("small", {}, way)),
    moving || t.status === "interrupted"
      ? h("progress", { max: "100", value: percent.toFixed(1), "aria-label": `${Math.round(percent)} percent` })
      : false,
    h("p", {}, line[t.status]),
    t.photos.length
      ? h(
          "div",
          { class: "thumbs" },
          ...t.photos.map((i) => {
            const src = thumbs.get(`${t.id}:${i}`);
            return src ? h("img", { src, alt: "Received photo" }) : h("span", { class: "thumb-wait" });
          }),
        )
      : false,
    h(
      "div",
      { class: "row" },
      t.incoming && t.status === "done" && button("Open folder", "open", t.id, "primary"),
      open && t.status !== "asking" && button("Cancel", "cancel", t.id),
      !open && button("Clear", "clear", t.id, "link"),
    ),
  );
}

function emptyStage(s: Snapshot): HTMLElement {
  return h(
    "div",
    { class: "empty", "data-key": "empty" },
    h("div", { class: "pair-art", "aria-hidden": "true" }, h("span", {}), h("span", {})),
    h("h2", {}, !s.online ? "You're not on a network" : "No one nearby yet"),
    !s.online
      ? h("p", {}, "Join the same Wi-Fi or cable network as your friend.")
      : h(
          "ul",
          {},
          h("li", {}, isAndroid ? "Beside is open on your friend's phone or computer" : "Beside is open on your friend's computer"),
          h("li", {}, "You're both on the same Wi-Fi or cable network"),
          h("li", {}, isAndroid ? "Visible on this network is on, on both devices" : "Visible on this network is on, on both computers"),
        ),
    s.online &&
      h("p", { class: "quiet" }, "If others can't see you, allow Beside for private networks in Windows Firewall."),
  );
}

function stage(s: Snapshot): HTMLElement {
  const p = s.peers.find((x) => x.id === selected);
  const hidden = !s.visible && h("p", { class: "banner" }, "You're hidden. Others can't find you until you turn Visible on.");
  const back = isAndroid ? h("div", { class: "topbar" }, button("← Friends", "back", "", "link")) : false;
  const waiting =
    sharedCount > 0 && !p?.connected
      ? h("p", { class: "banner" }, `${plural(sharedCount, "file")} from Share wait${sharedCount === 1 ? "s" : ""}. Connect to a friend, then send them.`)
      : false;
  if (!p) return h("main", {}, back, hidden, waiting, emptyStage(s));
  const list = s.transfers.filter((t) => t.peer === p.id).reverse();
  return h(
    "main",
    {},
    back,
    hidden,
    waiting,
    h(
      "section",
      {
        class: `machine ${colour(p.id)}${p.connected ? " lit" : ""}${p.connected && s.dragging ? " over" : ""}`,
        "data-key": p.id,
      },
      h("div", { class: "screen" }, ...screenContents(s, p)),
      h("div", { class: "neck" }),
      h("div", { class: "foot" }),
    ),
    p.connected && h("p", { class: "status" }, "Connected. You're asked before any file arrives."),
    h(
      "div",
      { class: "row manage" },
      p.connected && button("Disconnect", "disconnect", p.id, "link"),
      p.friend && button("Forget", "forget", p.id, "link"),
      button("Block", "block", p.id, "link danger"),
    ),
    list.length ? h("ul", { class: "transfers" }, ...list.map(transferCard)) : false,
  );
}

// ---------------------------------------------------------------- questions that need an answer

function pairDialog(p: Peer, pair: Pairing): Child[] {
  return [
    h("h2", { id: "ask-title" }, `${p.name} wants to connect`),
    h("p", { class: "computer" }, `on ${p.computer}`),
    pair.keyChanged
      ? h(
          "p",
          { class: "alert" },
          `Warning: you already know a ${p.name} on ${p.computer}, but this one has a different key. Accept only if they reinstalled Beside or changed computers.`,
        )
      : false,
    codeBlock(pair.code),
    h("p", {}, "Accept only if their screen shows the same code."),
    h(
      "div",
      { class: "row end" },
      button("Block", "block", p.id, "link danger"),
      button("Decline", "reject", p.id, "", { "data-default": true }),
      button("Accept", "confirm", p.id, "primary"),
    ),
  ];
}

function offerDialog(t: Transfer): Child[] {
  const files = fileLists.get(t.id);
  if (files === undefined) {
    fileLists.set(t.id, null);
    invoke<FileRow[]>("transfer_files", { id: t.id }).then((rows) => {
      fileLists.set(t.id, rows);
      render();
    });
  }
  // Programs and scripts first, so they can't hide at the bottom of a long list.
  const rows = [...(files ?? [])].sort((a, b) => Number(b.risky) - Number(a.risky));
  return [
    h("h2", { id: "ask-title" }, `${t.peerName} wants to send you ${t.count === 1 ? "a file" : plural(t.count, "file")}`),
    h("p", { class: "computer" }, `from ${t.peerComputer}`),
    h(
      "dl",
      { class: "facts" },
      h("div", {}, h("dt", {}, "Size"), h("dd", {}, size(t.total))),
      h("div", {}, h("dt", {}, "Free on your disk"), h("dd", {}, size(t.free))),
    ),
    !t.fits && h("p", { class: "alert" }, "There isn't enough free space for this."),
    t.risky
      ? h(
          "p",
          { class: "alert" },
          t.risky === 1
            ? `1 item is a program or script. It can harm your ${isAndroid ? "phone" : "PC"}. Accept only if you expected this.`
            : `${t.risky} items are programs or scripts. They can harm your ${isAndroid ? "phone" : "PC"}. Accept only if you expected them.`,
        )
      : false,
    h(
      "ul",
      { class: "files", tabindex: "0" },
      ...rows.map((f) =>
        h(
          "li",
          { class: f.risky ? "risky" : "" },
          h("span", { class: "path" }, f.path),
          h("span", { class: "kind" }, f.risky ? `${fileType(f.path)}, can run` : fileType(f.path)),
          h("span", { class: "bytes" }, size(f.size)),
        ),
      ),
    ),
    h("p", { class: "quiet" }, isAndroid ? "Saved to Download/Beside. Nothing is opened for you." : "Saved to Downloads\\Beside. Nothing is opened for you."),
    h(
      "div",
      { class: "row end" },
      button("Decline", "decline", t.id, "", { "data-default": true }),
      button("Accept", "accept", t.id, "primary", t.fits && files ? {} : { disabled: true }),
    ),
  ];
}

function dialog(s: Snapshot): { key: string; node: HTMLElement } | null {
  const asking = s.peers.find((p) => p.pairing?.stage === "asking");
  const offer = s.transfers.find((t) => t.status === "asking");
  const key = asking ? `pair:${asking.id}` : offer ? `offer:${offer.id}` : "";
  if (!key) return null;
  const body = asking ? pairDialog(asking, asking.pairing!) : offerDialog(offer!);
  return {
    key,
    node: h(
      "div",
      { class: "veil", "data-key": key },
      h("div", { class: "ask", role: "dialog", "aria-modal": "true", "aria-labelledby": "ask-title" }, ...body),
    ),
  };
}

// ---------------------------------------------------------------- drawing and acting

function loadThumbs(s: Snapshot): void {
  for (const t of s.transfers) {
    for (const index of t.photos) {
      const key = `${t.id}:${index}`;
      if (thumbs.has(key)) continue;
      thumbs.set(key, "");
      invoke<ArrayBuffer>("thumbnail", { id: t.id, index })
        .then((bytes) => createImageBitmap(new Blob([bytes]), { resizeHeight: 144, resizeQuality: "medium" }))
        .then((bitmap) => {
          const canvas = document.createElement("canvas");
          canvas.width = bitmap.width;
          canvas.height = bitmap.height;
          canvas.getContext("2d")!.drawImage(bitmap, 0, 0);
          thumbs.set(key, canvas.toDataURL("image/jpeg", 0.85));
          render();
        })
        .catch(() => {});
    }
  }
}

/** Asks for the permissions newer Android versions need, and says plainly what happens if refused. */
async function askPermissions(): Promise<void> {
  if (!isAndroid) return;
  const granted = await invoke<boolean>("ask_permissions");
  if (!granted)
    notice("Beside needs permission to find friends on this Wi-Fi. Allow it in Settings → Apps → Beside → Permissions.");
}

/** Files waiting from Android's Share menu. */
async function refreshShared(): Promise<void> {
  if (!isAndroid) return;
  sharedCount = await invoke<number>("shared_count");
  render();
}

function render(): void {
  const s = state;
  if (!s) return;
  if (!s.peers.some((p) => p.id === selected)) selected = s.peers[0]?.id ?? null;
  // Follow whoever just connected or is mid-pairing with us.
  const busy = s.peers.find((p) => p.pairing?.stage === "confirming");
  if (busy) {
    selected = busy.id;
    if (isAndroid) view = "friend";
  }
  document.documentElement.classList.toggle("in-friend", isAndroid && view === "friend");
  if (selected !== reportedActive) {
    reportedActive = selected;
    void invoke("set_active", { id: selected });
  }
  loadThumbs(s);

  const ask = dialog(s);
  const next = h(
    "div",
    { id: "app" },
    h("div", { class: "shell", inert: !!ask }, sidebar(s), stage(s)),
    ask?.node,
  );
  patch(document.getElementById("app")!, next);

  if ((ask?.key ?? "") !== shownDialog) {
    shownDialog = ask?.key ?? "";
    // The safe answer has the focus, so a stray Enter never accepts.
    document.querySelector<HTMLElement>("[data-default]")?.focus();
  }
}

let reportedActive: string | null = null;

let noticeTimer = 0;
function notice(text: string): void {
  const box = document.getElementById("notice")!;
  box.textContent = text;
  clearTimeout(noticeTimer);
  noticeTimer = window.setTimeout(() => (box.textContent = ""), 7000);
}

const actions: Record<string, (id: string) => Promise<unknown> | void> = {
  select: (id) => {
    selected = id;
    if (isAndroid && view !== "friend") {
      view = "friend";
      history.pushState({ view: "friend" }, "");
    }
    render();
  },
  back: () => {
    if (history.state?.view === "friend") history.back();
    else {
      view = "list";
      render();
    }
  },
  send_shared: async (id) => {
    await invoke("send_shared", { id });
    sharedCount = 0;
    render();
  },
  connect: (id) => invoke("connect", { id }),
  confirm: (id) => invoke("pair_answer", { id, yes: true }),
  reject: (id) => invoke("pair_answer", { id, yes: false }),
  disconnect: (id) => invoke("disconnect", { id }),
  forget: (id) => invoke("forget", { id }),
  block: (id) => invoke("block", { id }),
  unblock: (id) => invoke("unblock", { id }),
  files: (id) => invoke("pick_and_send", { id, kind: "files" }),
  photos: (id) => invoke("pick_and_send", { id, kind: "photos" }),
  folder: (id) => invoke("pick_and_send", { id, kind: "folder" }),
  accept: (id) => invoke("answer_offer", { id, accept: true }),
  decline: (id) => invoke("answer_offer", { id, accept: false }),
  cancel: (id) => invoke("cancel_transfer", { id }),
  clear: (id) => invoke("clear_transfer", { id }),
  open: (id) => invoke("open_folder", { id }),
  visible: async () => {
    const turningOn = !state?.visible;
    await invoke("set_visible", { visible: turningOn });
    if (turningOn) await askPermissions();
  },
  rename: () => {
    renaming = true;
    render();
    document.getElementById("name-input")?.focus();
  },
};

document.addEventListener("click", (event) => {
  const el = (event.target as Element).closest<HTMLElement>("[data-act]");
  if (!el) return;
  const result = actions[el.dataset.act!]?.(el.dataset.id ?? "");
  if (result) result.catch((problem) => notice(String(problem)));
});

document.addEventListener("submit", (event) => {
  event.preventDefault();
  const input = document.getElementById("name-input") as HTMLInputElement | null;
  renaming = false;
  if (input) void invoke("set_name", { name: input.value });
  render();
});

document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && renaming) {
    renaming = false;
    render();
  }
});

document.addEventListener("contextmenu", (event) => event.preventDefault());

// Android's Back button goes back through the screens it has pushed.
window.addEventListener("popstate", () => {
  if (!isAndroid) return;
  view = history.state?.view === "friend" ? "friend" : "list";
  render();
});

// A field under the on-screen keyboard is brought into view, so it is never hidden.
document.addEventListener("focusin", (event) => {
  const target = event.target as HTMLElement;
  if (isAndroid && (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement)) {
    setTimeout(() => target.scrollIntoView({ block: "center" }), 300);
  }
});

// Files may be shared into Beside while it is in the background.
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") void refreshShared();
});

await listen<Snapshot>("state", (event) => {
  state = event.payload;
  render();
});
await listen<string>("notice", (event) => notice(event.payload));
isAndroid = (await invoke<string>("platform")) === "android";
document.documentElement.classList.toggle("android", isAndroid);
state = await invoke<Snapshot>("snapshot");
render();
if (isAndroid) {
  await refreshShared();
  if (state?.visible) await askPermissions();
}

export {};
