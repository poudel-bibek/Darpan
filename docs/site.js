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
// Darpan doesn't install on a phone or tablet, so there the page offers to send itself to a computer
if (phone) {
  document.documentElement.classList.add("phone");
  const send = document.querySelector(".handoff .btn"), url = "https://" + location.host + location.pathname + "#download";
  if (send && !navigator.share) send.textContent = "Copy the link";
  if (send) send.onclick = async () => {
    if (navigator.share) return navigator.share({ title: "Darpan", url }).catch(() => {});   // closed without sending
    await navigator.clipboard.writeText(url);
    send.textContent = "Copied";
    setTimeout(() => (send.textContent = "Copy the link"), 1400);
  };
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

const still = matchMedia("(prefers-reduced-motion: reduce)");

// A picture is a list of moments: "@part +class -class >target milliseconds". The styles do the moving; this only
// turns the pages.
function play(stage) {
  const set = stage.querySelector(".set"), finished = set.className;
  const moments = stage.dataset.play.split("|").map((m) => m.trim().split(/\s+/));
  let at = 0, from = 0, timer = 0, on = false, hand = false;
  const clear = () => { at = 0; set.className = "set live"; };
  const turn = () => {
    let wait = 0;
    for (const t of moments[at++]) {
      if (/^\d+$/.test(t)) wait = +t;
      else if (t[0] === ">") aim(t.slice(1));
      else if (t[0] === "-") set.classList.remove(t.slice(1));
      else if (t[0] !== "@") set.classList.add(t);
    }
    return wait;
  };
  const step = () => {
    if (at === moments.length) clear();
    timer = setTimeout(step, turn());
  };
  const aim = (name) => {
    const goal = set.querySelector(`[data-p="${name}"]`), [x, y] = (goal.dataset.aim || ".62 .55").split(" ");
    const to = goal.getBoundingClientRect(), box = set.getBoundingClientRect(), em = parseFloat(getComputedStyle(set).fontSize);
    set.style.setProperty("--px", (to.left + to.width * x - box.left) / em + "em");
    set.style.setProperty("--py", (to.top + to.height * y - box.top) / em + "em");
  };
  // a click takes over from the show
  for (const b of set.querySelectorAll("[data-pick]")) b.onclick = () => {
    clearTimeout(timer);
    hand = true;
    set.classList.remove("press", "front-1", "front-2", "front-3");
    set.classList.add("live", "hand", "front-" + b.dataset.pick);
  };
  // start over, or at the step someone chose
  const begin = () => { clear(); while (at < from) turn(); from = 0; };
  // choosing a step brings the picture into view and plays from there, or shows how it ends when nothing should move
  for (const b of stage.parentNode.querySelectorAll(":scope > ol [data-go]")) b.onclick = () => {
    from = moments.findIndex((m) => m[0] === "@" + b.dataset.go);
    clearTimeout(timer);
    if (still.matches) { begin(); do turn(); while (at < moments.length - 2 && moments[at][0][0] !== "@"); }
    else if (on) { begin(); step(); }
    stage.scrollIntoView({ block: "nearest" });
  };
  // wait at the first moment, so nothing jumps back when the picture comes into view
  if (!still.matches) { clear(); turn(); }
  return (visible) => {
    if (hand || visible === on) return;
    on = visible;
    clearTimeout(timer);
    if (still.matches) { if (!set.classList.contains("live")) set.className = finished; }
    else if (on) { begin(); void set.offsetWidth; step(); }
  };
}

// One sketch, drawn on both screens at once
function draw(stage) {
  const sheets = [...stage.querySelectorAll(".sketch")].map((s) => ({ paths: [...s.querySelectorAll("path[pathLength]")], pen: s.querySelector(".pen") }));
  const sizes = sheets[0].paths.map((p) => { p.removeAttribute("pathLength"); const n = p.getTotalLength(); p.setAttribute("pathLength", 1); return n; });
  const total = sizes.reduce((a, b) => a + b), speed = 260, hold = 3000;
  let frame = 0, begun = 0, on = false;
  const show = (now) => {
    begun ||= now;
    let left = ((now - begun) / 1000) * speed;
    if (left > total + (hold / 1000) * speed) { begun = now; left = 0; }
    let i = 0;
    while (i < sizes.length && left >= sizes[i]) left -= sizes[i++];
    const last = sheets[0].paths[Math.min(i, sizes.length - 1)], spot = last.getPointAtLength(i < sizes.length ? left : sizes.at(-1));
    for (const { paths, pen } of sheets) {
      paths.forEach((p, k) => {
        const part = k < i ? 1 : k === i ? left / sizes[k] : 0;
        p.style.strokeDashoffset = 1 - part;
        p.style.visibility = part ? "visible" : "hidden";
      });
      pen.setAttribute("transform", `translate(${spot.x} ${spot.y})`);
    }
    frame = requestAnimationFrame(show);
  };
  if (!still.matches) sheets.forEach(({ paths }) => paths.forEach((p) => (p.style.visibility = "hidden")));
  return (visible) => {
    if (visible === on || still.matches) return;
    on = visible;
    cancelAnimationFrame(frame);
    stage.querySelector(".set").classList.add("live");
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
