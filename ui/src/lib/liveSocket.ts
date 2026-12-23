import { connectionStatus, signedOutOf } from './stores';

export interface LiveSocketOptions {
  /** Path on this page's server. */
  path: string;
  /** WebSocket subprotocol to ask for. */
  protocol?: string;
  /**
   * `mayHaveMissed` is true after a gap: the socket was open before, or an
   * earlier attempt failed, so events since page load may have been missed.
   */
  onOpen?: (socket: WebSocket, mayHaveMissed: boolean) => void;
  /** A message, parsed. One that isn't JSON is ignored. */
  onMessage: (data: unknown, socket: WebSocket) => void;
  /** The socket closed, or couldn't be opened. It is retried by itself. */
  onDown?: () => void;
}

/**
 * Keep a WebSocket to this page's server open, reconnecting whenever it
 * drops, and `connectionStatus` up to date. Returns a function that closes it.
 */
export function keepSocketOpen({ path, protocol, onOpen, onMessage, onDown }: LiveSocketOptions): () => void {
  // Also clears the "disconnected" left by closing another document's socket,
  // so moving between documents doesn't flash "offline".
  connectionStatus.set('connecting');
  let ws: WebSocket | null = null;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let backoff = 1000;
  let closed = false;
  // Consecutive failed attempts since the last open. A blip shows as
  // "reconnecting"; once this many attempts have failed (about 15s of
  // backoff) the status becomes "disconnected" (shown as "offline"), while
  // retries continue in the background.
  let failedAttempts = 0;
  const OFFLINE_AFTER_FAILURES = 4;
  // False only until the first attempt has settled: a first connection that
  // opens at once has nothing to have missed.
  let hadAttempt = false;

  function connect() {
    if (closed) return;

    const scheme = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const url = `${scheme}//${window.location.host}${path}`;

    // Handlers ignore a socket that has been replaced: reconnectNow() can
    // start a new one while an old one is still closing, and that old one's
    // close must not schedule a second reconnect.
    const sock = new WebSocket(url, protocol);
    ws = sock;

    sock.onopen = () => {
      if (closed || ws !== sock) return;
      backoff = 1000;
      failedAttempts = 0;
      connectionStatus.set('connected');
      signedOutOf.set(null);
      const mayHaveMissed = hadAttempt;
      hadAttempt = true;
      onOpen?.(sock, mayHaveMissed);
    };

    sock.onmessage = (e) => {
      if (closed || ws !== sock) return;
      try {
        onMessage(JSON.parse(e.data), sock);
      } catch {
        // ignore malformed messages
      }
    };

    sock.onclose = () => {
      if (closed || ws !== sock) return;
      hadAttempt = true;
      failedAttempts++;
      connectionStatus.set(failedAttempts >= OFFLINE_AFTER_FAILURES ? 'disconnected' : 'reconnecting');
      onDown?.();
      reconnectTimer = setTimeout(() => {
        reconnectTimer = null;
        backoff = Math.min(backoff * 2, 30000);
        connect();
      }, backoff);
    };

    sock.onerror = () => {
      sock.close();
    };
  }

  // The network coming back, or the tab becoming visible again (a laptop
  // waking from sleep, a backgrounded tab), is a good moment to retry: don't
  // make the reader wait out a backoff that may have grown to 30s. Only when
  // the socket is down; an open or opening one is left alone.
  function reconnectNow() {
    if (closed || document.visibilityState === 'hidden') return;
    if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) return;
    // The socket being replaced failed; its close will be ignored, so record
    // the gap here.
    hadAttempt = true;
    if (reconnectTimer) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
    backoff = 1000;
    connect();
  }
  window.addEventListener('online', reconnectNow);
  document.addEventListener('visibilitychange', reconnectNow);

  connect();

  return () => {
    closed = true;
    window.removeEventListener('online', reconnectNow);
    document.removeEventListener('visibilitychange', reconnectNow);
    if (reconnectTimer) clearTimeout(reconnectTimer);
    ws?.close();
    connectionStatus.set('disconnected');
  };
}
