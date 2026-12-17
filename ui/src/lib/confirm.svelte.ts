// A promise-based confirm dialog, so dangerous actions read naturally:
//   if (await ask({ title: "Delete?", ... })) { ... }

export interface Ask {
  title: string;
  body: string;
  confirm: string;
  danger?: boolean;
}

export const dialog = $state({ current: null as (Ask & { resolve: (ok: boolean) => void }) | null });

export function ask(a: Ask): Promise<boolean> {
  dialog.current?.resolve(false);
  return new Promise((resolve) => {
    dialog.current = { ...a, resolve };
  });
}

export function answer(ok: boolean) {
  const c = dialog.current;
  dialog.current = null;
  c?.resolve(ok);
}
