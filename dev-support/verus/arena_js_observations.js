// Run with qjs --test262. Observe a real full collection across job boundaries.
const live = Symbol("live");
const liveRef = new WeakRef(live);
let released = Symbol("released");
const releasedRef = new WeakRef(released);
const key = ["runtime", "key"].join("-");
const holder = { [key]: 17, [live]: 23 };

Promise.resolve().then(() => {
    $262.gc();
    if (releasedRef.deref() !== released) throw new Error("lost the rooted symbol");
    released = null;
}).then(() => {
    $262.gc();
    const collected = releasedRef.deref() === undefined;
    const retained = liveRef.deref() === live;
    if (!collected || !retained) throw new Error("unexpected symbol liveness");
    print("unrooted collected", collected, "rooted retained", retained);

    for (let i = 0; i < 128; i++) {
        const temporary = { ["key-" + i]: Symbol("temporary") };
        if (temporary["key-" + i].description !== "temporary") throw new Error("wrong symbol");
    }
}).then(() => {
    $262.gc();
    const name = ["runtime", "key"].join("-");
    if (holder[name] !== 17 || holder[live] !== 23) throw new Error("wrong property");
    print("property values", holder[name], holder[live]);
});
