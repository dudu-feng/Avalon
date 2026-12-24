// Minimal hook runner for IPC race tests; effects run after render and retain cleanup ownership.
export function createHookHarness() {
  const slots: unknown[] = [];
  const effects = new Map<number, { deps?: unknown[]; cleanup?: () => void }>();
  let cursor = 0;
  let pending: (() => void)[] = [];
  const same = (a?: unknown[], b?: unknown[]) => a && b && a.length === b.length && a.every((v, i) => Object.is(v, b[i]));
  const react = {
    useState<T>(initial: T | (() => T)) {
      const i = cursor++;
      if (!(i in slots)) slots[i] = typeof initial === 'function' ? (initial as () => T)() : initial;
      return [slots[i] as T, (value: T | ((old: T) => T)) => {
        slots[i] = typeof value === 'function' ? (value as (old: T) => T)(slots[i] as T) : value;
      }] as const;
    },
    useRef<T>(initial: T) {
      const i = cursor++;
      if (!(i in slots)) slots[i] = { current: initial };
      return slots[i] as { current: T };
    },
    useEffect(setup: () => void | (() => void), deps?: unknown[]) {
      const i = cursor++;
      const old = effects.get(i);
      if (old && same(old.deps, deps)) return;
      pending.push(() => {
        old?.cleanup?.();
        effects.set(i, { deps, cleanup: setup() || undefined });
      });
    },
    useMemo<T>(compute: () => T, deps: unknown[]) {
      const i = cursor++;
      const old = slots[i] as { deps: unknown[]; value: T } | undefined;
      if (!old || !same(old.deps, deps)) slots[i] = { deps, value: compute() };
      return (slots[i] as { value: T }).value;
    },
    useCallback<T>(fn: T, deps: unknown[]) { return react.useMemo(() => fn, deps); },
    useSyncExternalStore(_subscribe: unknown, snapshot: () => unknown) { return snapshot(); },
  };
  return {
    react,
    render<T>(fn: () => T) {
      cursor = 0;
      const result = fn();
      const work = pending;
      pending = [];
      work.forEach((setup) => setup());
      return result;
    },
    dispose() {
      effects.forEach((effect) => effect.cleanup?.());
      effects.clear();
    },
  };
}

export function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

export async function flushHooks() {
  // Drain chained async IPC continuations without wall-clock sleeps.
  for (let i = 0; i < 20; i++) await Promise.resolve();
}
