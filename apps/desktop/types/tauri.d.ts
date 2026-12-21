// Tauri's API, injected by `withGlobalTauri` in tauri.conf.json.
interface Window {
  __TAURI__: {
    core: {
      invoke<T = any>(
        cmd: string,
        args?: Record<string, unknown> | ArrayBuffer | Uint8Array | number[],
        options?: { headers: Record<string, string> },
      ): Promise<T>;
      convertFileSrc(path: string, protocol?: string): string;
    };
    event: {
      listen<T = any>(event: string, handler: (event: { payload: T }) => void): Promise<() => void>;
    };
    window: { getCurrentWindow(): any };
    webviewWindow: { getCurrentWebviewWindow(): any };
  };
}
