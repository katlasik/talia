export type Mode = 'onsite' | 'online';

export class ApiError extends Error {
  constructor(
    message: string,
    readonly code: string,
    readonly status: number,
  ) {
    super(message);
  }
}

export async function request<T>(path: string, method = 'GET', body?: unknown): Promise<T> {
  let response: Response;
  try {
    response = await fetch(`/api${path}`, {
      method,
      headers: body === undefined ? {} : { 'Content-Type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch {
    throw new ApiError('Brak połączenia. Sprawdź internet i spróbuj ponownie.', 'offline', 0);
  }
  const text = await response.text();
  let data: { message?: string; code?: string } | null = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    // Not JSON: an error page from a proxy, handled below.
  }
  if (!response.ok) {
    throw new ApiError(
      data?.message ?? 'Coś nie działa po naszej stronie. Spróbuj za chwilę albo zadzwoń.',
      data?.code ?? 'unknown',
      response.status,
    );
  }
  return data as T;
}

export const find = <T extends HTMLElement = HTMLElement>(selector: string, root: ParentNode = document): T => {
  const element = root.querySelector<T>(selector);
  if (!element) throw new Error(`Missing element: ${selector}`);
  return element;
};

/** Creates an element; children are always inserted as text or nodes, never as HTML. */
export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  props: Partial<HTMLElementTagNameMap[K]> & { attrs?: Record<string, string> } = {},
  ...children: (Node | string)[]
): HTMLElementTagNameMap[K] {
  const { attrs, ...rest } = props;
  const node = Object.assign(document.createElement(tag), rest);
  for (const [name, value] of Object.entries(attrs ?? {})) node.setAttribute(name, value);
  node.append(...children);
  return node;
}

export function showMessage(box: HTMLElement, text: string, error = true) {
  box.textContent = text;
  box.classList.toggle('error', error);
  box.hidden = false;
}

export const errorText = (error: unknown) =>
  error instanceof ApiError ? error.message : 'Coś poszło nie tak. Odśwież stronę i spróbuj ponownie.';

/* Times come from the API as Polish local time, e.g. 2027-01-04T09:00:00+01:00.
   We read the date and hour as written, so a visitor's own time zone never shifts them. */
export const dateOf = (iso: string) => iso.slice(0, 10);
export const hourOf = (iso: string) => iso.slice(11, 16);

export function formatDate(date: string, options: Intl.DateTimeFormatOptions = { weekday: 'long', day: 'numeric', month: 'long' }) {
  return new Intl.DateTimeFormat('pl-PL', { ...options, timeZone: 'UTC' }).format(new Date(`${date}T00:00:00Z`));
}
export const formatSlot = (iso: string) => `${formatDate(dateOf(iso))}, ${hourOf(iso)}`;
