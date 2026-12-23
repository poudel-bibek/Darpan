document.documentElement.classList.add("js");

// The visitor's own system: its name on the buttons, and its downloads on top
const agent = ((navigator.userAgentData?.platform || "") + " " + navigator.userAgent).toLowerCase();
const phone = /android|iphone|ipad/.test(agent) || (agent.includes("mac") && navigator.maxTouchPoints > 1);
const os = phone ? "" : agent.includes("win") ? "windows" : agent.includes("linux") ? "linux" : agent.includes("mac") ? "macos" : "";
const pick = (name) => { const tab = document.getElementById("os-" + name); if (tab) tab.checked = true; return tab; };
if (os) {
  pick(os);
  for (const e of document.querySelectorAll(".for-os")) e.textContent = " for " + { windows: "Windows", linux: "Linux", macos: "Mac" }[os];
}
const fromHash = () => { if (/^#(macos|windows|linux)$/.test(location.hash) && pick(location.hash.slice(1))) document.getElementById("download").scrollIntoView(); };
addEventListener("hashchange", fromHash);
fromHash();

for (const b of document.querySelectorAll(".cmd button")) {
  if (!navigator.clipboard) break;
  b.hidden = false;
  b.onclick = async () => {
    await navigator.clipboard.writeText(b.previousElementSibling.textContent);
    b.textContent = "Copied";
    setTimeout(() => (b.textContent = "Copy"), 1400);
  };
}

// Pictures that stand on the water get their reflection: a second copy, upside down, that follows every change
for (const set of document.querySelectorAll(".big .set, [data-draw] .set, .set:has(.solo), .set:has(.gauge)")) {
  const twin = set.cloneNode(true);
  twin.classList.add("mirror");
  twin.inert = true;
  twin.removeAttribute("role");
  twin.setAttribute("aria-hidden", "true");
  set.parentNode.prepend(twin);
}

const still = matchMedia("(prefers-reduced-motion: reduce)");

// A scene is a list of moments: "+class -class >target milliseconds". The styles do the moving; this only turns the pages.
function play(stage) {
  const sets = [...stage.querySelectorAll(".set")], lead = sets.at(-1), first = lead.className;
  const moments = stage.dataset.play.split("|").map((m) => m.trim().split(/\s+/));
  let at = 0, timer = 0, on = false, hand = false;
  const each = (f) => sets.forEach((s) => f(s.classList));
  const clear = () => sets.forEach((s) => { s.className = "set live" + (s === lead ? "" : " mirror"); });
  const step = () => {
    if (at === moments.length) { at = 0; clear(); }
    let wait = 0;
    for (const t of moments[at++]) {
      if (/^\d+$/.test(t)) wait = +t;
      else if (t[0] === ">") aim(t.slice(1));
      else if (t[0] === "-") each((c) => c.remove(t.slice(1)));
      else each((c) => c.add(t));
    }
    timer = setTimeout(step, wait);
  };
  const aim = (name) => {
    const goal = lead.querySelector(`[data-p="${name}"]`), [x, y] = (goal.dataset.aim || ".62 .55").split(" ");
    const to = goal.getBoundingClientRect(), box = lead.getBoundingClientRect(), em = parseFloat(getComputedStyle(lead).fontSize);
    for (const s of sets) {
      s.style.setProperty("--px", (to.left + to.width * x - box.left) / em + "em");
      s.style.setProperty("--py", (to.top + to.height * y - box.top) / em + "em");
    }
  };
  // a click takes over from the show
  for (const b of lead.querySelectorAll("[data-pick]")) b.onclick = () => {
    const n = b.dataset.pick;
    clearTimeout(timer);
    if (!hand) { hand = true; each((c) => { c.remove("end", "press", "busy-1", "busy-2", "busy-3"); c.add("live", "hand"); }); }
    const open = () => each((c) => { c.remove("busy-" + n, "front-1", "front-2", "front-3"); c.add("on-" + n, "front-" + n); });
    if (lead.classList.contains("on-" + n)) return open();
    each((c) => { c.remove("busy-1", "busy-2", "busy-3"); c.add("busy-" + n); });
    timer = setTimeout(open, 600);
  };
  return (visible) => {
    if (hand || visible === on) return;
    on = visible;
    clearTimeout(timer);
    if (still.matches) return sets.forEach((s) => (s.className = first + (s === lead ? "" : " mirror")));
    if (on) { at = 0; clear(); void lead.offsetWidth; step(); }
  };
}

// One lotus, drawn on both screens at once
function draw(stage) {
  const sheets = [...stage.querySelectorAll(".lotus")].map((s) => ({ paths: [...s.querySelectorAll("path[pathLength]")], pen: s.querySelector(".pen") }));
  const sizes = sheets[0].paths.map((p) => { p.removeAttribute("pathLength"); const n = p.getTotalLength(); p.setAttribute("pathLength", 1); return n; });
  const total = sizes.reduce((a, b) => a + b), speed = 330, hold = 2600;
  let frame = 0, begun = 0, on = false;
  const show = (now) => {
    begun ||= now;
    let left = ((now - begun) / 1000) * speed;
    if (left > total + (hold / 1000) * speed) { begun = now; left = 0; }
    let i = 0;
    while (i < sizes.length && left >= sizes[i]) left -= sizes[i++];
    const over = i === sizes.length, tip = sheets[0].paths[Math.min(i, sizes.length - 1)];
    const spot = over ? null : tip.getPointAtLength(left);
    for (const { paths, pen } of sheets) {
      paths.forEach((p, k) => {
        const part = k < i ? 1 : k === i ? left / sizes[k] : 0;
        p.style.strokeDashoffset = 1 - part;
        p.style.visibility = part ? "visible" : "hidden";
        p.style.fillOpacity = part < 1 ? 0 : 1;
      });
      if (spot) pen.setAttribute("transform", `translate(${spot.x} ${spot.y})`);
    }
    frame = requestAnimationFrame(show);
  };
  return (visible) => {
    if (visible === on || still.matches) return;
    on = visible;
    cancelAnimationFrame(frame);
    stage.querySelectorAll(".set").forEach((s) => s.classList.add("live"));
    if (on) { begun = 0; frame = requestAnimationFrame(show); }
  };
}

// Nothing moves unless someone is looking at it
const shows = new Map();
const watch = new IntersectionObserver((seen) => {
  for (const s of seen) {
    s.target.classList.toggle("away", !s.isIntersecting);
    shows.get(s.target)(s.isIntersecting);
  }
}, { threshold: .25 });
for (const stage of document.querySelectorAll("[data-play], [data-draw]")) {
  shows.set(stage, "draw" in stage.dataset ? draw(stage) : play(stage));
  watch.observe(stage);
}
