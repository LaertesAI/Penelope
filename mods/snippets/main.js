// /snip save NAME TEXT stores a block, /snip NAME puts it into the input, /snip rm NAME deletes it.
// Nothing is sent: the person reads the input and presses Enter.
let blocks = {};
const ready = penelope.storage.get("blocks").then((saved) => {
  blocks = saved || {};
  show();
});

function show() {
  const names = Object.keys(blocks).sort();
  penelope.ui.set("panel", names.length ? {
    title: "Text blocks",
    buttons: names.slice(0, 12).map((name) => ({ id: name, text: name })),
  } : null);
}

function insert(name) {
  if (blocks[name]) penelope.composer.insert(blocks[name]);
  else penelope.ui.toast("No block named " + name);
}

penelope.commands.register("snip", "Text blocks: save NAME TEXT, rm NAME, NAME", async (args) => {
  await ready;
  const [first, second, ...rest] = args.split(/\s+/);
  if (first === "save" && second && rest.length) {
    blocks[second] = args.slice(args.indexOf(second) + second.length).trim();
    await penelope.storage.set("blocks", blocks);
    penelope.ui.toast("Saved " + second);
    show();
  } else if (first === "rm" && second) {
    delete blocks[second];
    await penelope.storage.set("blocks", blocks);
    show();
  } else {
    insert(first);
  }
});

penelope.on("click", ({ slot, id }) => {
  if (slot === "panel") insert(id);
});
