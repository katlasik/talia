import { dateOf, el, errorText, formatDate, hourOf, request, type Mode } from './api';

interface Availability {
  from: string;
  to: string;
  /** `taken` hours are booked by someone else: shown crossed out. */
  days: { date: string; slots: string[]; taken: string[] }[];
}
interface Query {
  service: string;
  mode: Mode;
  /** Manage token of a visit being moved. */
  moving?: string;
}

const WEEKDAYS = ['pn', 'wt', 'śr', 'cz', 'pt', 'sb', 'nd'];
const monthOf = (date: string) => date.slice(0, 7);
const shiftMonth = (month: string, by: number) => {
  const [year, index] = month.split('-').map(Number);
  return new Date(Date.UTC(year, index - 1 + by, 1)).toISOString().slice(0, 7);
};

/** Month view with free hours for the chosen day. Loads the whole booking horizon at once. */
export class SlotCalendar {
  private data: Availability = { from: '', to: '', days: [] };
  private month = '';
  private day = '';
  private slot: string | null = null;
  private query: Query | null = null;
  private loads = 0;

  constructor(
    private readonly root: HTMLElement,
    private readonly onPick: (slot: string | null) => void,
  ) {}

  /** `wanted` is preselected when it is still free. */
  async load(query: Query, wanted?: string | null) {
    const current = ++this.loads;
    this.query = query;
    this.status('Sprawdzam wolne terminy…');
    this.pick(null);
    const params = new URLSearchParams({ service: query.service, mode: query.mode });
    if (query.moving) params.set('moving', query.moving);
    try {
      const data = await request<Availability>(`/availability?${params}`);
      if (current !== this.loads) return;
      this.data = data;
    } catch (error) {
      if (current !== this.loads) return;
      const retry = el('button', { type: 'button', onclick: () => void this.load(query, wanted) }, 'Spróbuj ponownie');
      this.status(`${errorText(error)} `, retry);
      return;
    }
    const days = this.data.days.filter((d) => d.slots.length);
    if (!days.length) {
      this.status('Nie ma teraz wolnych terminów w tej formie. Wybierz drugą formę wizyty albo zadzwoń.');
      return;
    }
    const match = wanted && days.find((d) => d.slots.includes(wanted));
    this.day = match ? match.date : days[0].date;
    this.month = monthOf(this.day);
    if (match) this.pick(wanted);
    this.render();
  }

  reload() {
    if (this.query) return this.load(this.query);
  }

  /** Drops the selection, e.g. when the time was typed in by hand. */
  clear() {
    if (!this.slot) return;
    this.pick(null);
    this.render();
  }

  private pick(slot: string | null) {
    this.slot = slot;
    this.onPick(slot);
  }

  private status(text: string, ...extra: Node[]) {
    this.root.replaceChildren(el('p', { className: 'cal-status', attrs: { role: 'status' } }, text, ...extra));
  }

  private render() {
    this.root.replaceChildren(this.renderMonth(), this.renderTimes());
  }

  private rerender(focus: string) {
    this.render();
    this.root.querySelector<HTMLElement>(focus)?.focus();
  }

  private renderMonth() {
    const { from, to, days } = this.data;
    const open = new Map(days.map((d) => [d.date, d.slots.length > 0]));
    const arrow = (by: number, label: string, sign: string) =>
      el(
        'button',
        {
          type: 'button',
          disabled: by < 0 ? this.month <= monthOf(from) : this.month >= monthOf(to),
          onclick: () => {
            this.month = shiftMonth(this.month, by);
            this.rerender(`[data-step="${by}"]:enabled, [data-step]:enabled`);
          },
          attrs: { 'aria-label': label, 'data-step': String(by) },
        },
        sign,
      );

    const grid = el('div', { className: 'cal-grid' });
    for (const name of WEEKDAYS) grid.append(el('span', { className: 'name', attrs: { 'aria-hidden': 'true' } }, name));
    const first = new Date(`${this.month}-01T00:00:00Z`);
    for (let i = 0; i < (first.getUTCDay() + 6) % 7; i++) grid.append(el('span'));
    for (const cursor = new Date(first); cursor.getUTCMonth() === first.getUTCMonth(); cursor.setUTCDate(cursor.getUTCDate() + 1)) {
      const date = cursor.toISOString().slice(0, 10);
      const label = String(cursor.getUTCDate());
      grid.append(
        open.has(date)
          ? el(
              'button',
              {
                type: 'button',
                className: open.get(date) ? 'day' : 'day full',
                onclick: () => {
                  this.day = date;
                  if (this.slot && dateOf(this.slot) !== date) this.pick(null);
                  this.rerender(`[data-date="${date}"]`);
                },
                attrs: {
                  'data-date': date,
                  'aria-pressed': String(date === this.day),
                  'aria-label': `${formatDate(date)}, ${open.get(date) ? 'są wolne godziny' : 'wszystkie godziny zajęte'}`,
                },
              },
              label,
            )
          : el('span', { className: 'day' }, label),
      );
    }
    const title = formatDate(`${this.month}-01`, { month: 'long', year: 'numeric' });
    return el(
      'div',
      {},
      el(
        'div',
        { className: 'cal-head' },
        arrow(-1, 'Poprzedni miesiąc', '‹'),
        el('strong', { attrs: { 'aria-live': 'polite' } }, title),
        arrow(1, 'Następny miesiąc', '›'),
      ),
      grid,
    );
  }

  private renderTimes() {
    const day = this.data.days.find((d) => d.date === this.day);
    const taken = new Set(day?.taken);
    const slots = [...(day?.slots ?? []), ...taken].sort();
    const buttons = slots.map((slot) =>
      taken.has(slot)
        ? el('button', { type: 'button', disabled: true, attrs: { 'aria-label': `${hourOf(slot)}, zajęte` } }, hourOf(slot))
        : el(
        'button',
        {
          type: 'button',
          onclick: () => {
            this.pick(slot);
            this.rerender(`[data-slot="${slot}"]`);
          },
          attrs: { 'data-slot': slot, 'aria-pressed': String(slot === this.slot) },
        },
        hourOf(slot),
      ),
    );
    return el(
      'div',
      { className: 'cal-times' },
      el('h3', {}, formatDate(this.day, { weekday: 'long', day: 'numeric', month: 'long' })),
      el('div', {}, ...buttons),
      el('p', {}, 'Godziny według czasu polskiego.'),
    );
  }
}
