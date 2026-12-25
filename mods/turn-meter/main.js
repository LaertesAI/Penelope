// Time, tokens and cost of the last answer. The sum of the day is kept in the storage of the mod.
const today = () => new Date().toISOString().slice(0, 10);
const euro = (n) => n.toFixed(n < 0.1 ? 4 : 2) + " EUR";
let day = { date: today(), answers: 0, ms: 0, tokens: 0, eur: 0 };
const ready = penelope.storage.get("day").then((saved) => {
  if (saved && saved.date === day.date) day = saved;
});

function show() {
  penelope.ui.set("panel", {
    title: "Today",
    lines: [`${day.answers} answers`, `${Math.round(day.ms / 1000)} s`, `${day.tokens} tokens`, euro(day.eur)],
  });
}

penelope.on("answer_end", async ({ ok, ms, tokens_in, tokens_out, eur }) => {
  await ready;
  if (day.date !== today()) day = { date: today(), answers: 0, ms: 0, tokens: 0, eur: 0 };
  day.answers += 1;
  day.ms += ms;
  day.tokens += tokens_in + tokens_out;
  day.eur += eur;
  penelope.storage.set("day", day);
  penelope.ui.set("status", {
    text: `${(ms / 1000).toFixed(1)} s · ${tokens_in + tokens_out} tokens · ${euro(eur)}`,
    title: ok ? "Last answer" : "The last answer failed",
  });
  show();
});
