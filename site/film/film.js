/* global gsap */
// "One window for the whole job": one request followed from chat to browser, another computer,
// email, a quit app, Slack and a server. 30 s at 128 BPM; a bar is 1.875 s.
const bar = (n) => n * 1.875;
const $ = (selector) => document.querySelector(selector);
const PROMPT = "Add a monthly / yearly toggle to the pricing page.";
const COMMAND = "curl -fsSL https://relay.ferryx.dev/install.sh | bash";
const REPLY = "Yes, shipping it now.";
const TESTS = 48;
const QUIT = 14.6;
const REOPEN = 17.0;
const RUN_FROM = 13.75;
const RUN_TO = 16.6;

const typed = (text, t, from, seconds) => text.slice(0, Math.round(Math.max(0, Math.min(1, (t - from) / seconds)) * text.length));

// Text that depends on time; everything that moves is on the timeline.
function draw(t) {
  // The first frame is also the poster, so the request is already on screen.
  $("#typed").textContent = t < bar(1) ? typed(PROMPT, t, -1.5, 2.9) : "Message Claude Code";
  $("#typed").style.color = t < bar(1) ? "#fff9ef" : "";
  $("#replyText").textContent = typed(REPLY, t, 11.1, 0.75);
  const passed = Math.round(Math.max(0, Math.min(1, (t - RUN_FROM) / (RUN_TO - RUN_FROM))) * TESTS);
  $("#runText").textContent = "Running tests " + passed + " / " + TESTS;
  $("#taskN").textContent = passed + " / " + TESTS;
  $("#taskText").textContent = passed === TESTS ? "Ferryx is closed. Claude Code has finished" : "Ferryx is closed. Claude Code is still running tests";
  $("#taskBar").style.transform = "scaleX(" + passed / TESTS + ")";
  $("#term").textContent = "$ " + typed(COMMAND, t, bar(12.5) + 0.05, 0.85) + (t > bar(12.5) + 1.15 ? "\n\nConnected to Ferryx" : "");
}

const tl = gsap.timeline({ paused: true });
const arrive = (selector, at) => tl.fromTo(selector, { autoAlpha: 0, y: 18 }, { autoAlpha: 1, y: 0, duration: 0.4, ease: "expo.out" }, at);
const gone = (selector, at, duration = 0.15) => tl.to(selector, { autoAlpha: 0, duration, ease: "power2.in" }, at);
/** The pointer lives inside the control it clicks, so it lands there whatever the camera does. */
const click = (cursor, at, dx, dy) => {
  tl.fromTo(cursor, { autoAlpha: 0, x: dx, y: dy }, { autoAlpha: 1, x: 0, y: 0, duration: 0.7, ease: "power3.inOut" }, at - 0.8)
    .to(cursor, { scale: 0.8, duration: 0.07, ease: "power2.in" }, at - 0.07)
    .to(cursor, { scale: 1, duration: 0.22, ease: "expo.out" }, at)
    .to(cursor, { autoAlpha: 0, duration: 0.2 }, at + 0.55);
};
const flip = (page, at) => {
  tl.to(page + " .toggle i", { x: 144, duration: 0.3, ease: "power3.out" }, at)
    .to(page + " .toggle span:nth-of-type(1)", { color: "#52525b", duration: 0.2 }, at)
    .to(page + " .toggle span:nth-of-type(2)", { color: "#ffffff", duration: 0.2 }, at)
    .to(page + " .mo", { autoAlpha: 0, y: -14, duration: 0.14, ease: "power2.in" }, at)
    .fromTo(page + " .yr", { autoAlpha: 0, y: 18 }, { autoAlpha: 1, y: 0, duration: 0.35, ease: "expo.out" }, at + 0.12);
};
const caption = (selector, from, to) => {
  tl.fromTo(selector, { autoAlpha: 0, y: 26 }, { autoAlpha: 1, y: 0, duration: 0.35, ease: "expo.out" }, from);
  if (to) gone(selector, to - 0.14, 0.14);
};

gsap.set(".cursor, #ask, #work, #say, .act, #card, #run, #pass, #mNew, #reply, #task, #slackScene, #server, #end, #m1, #m2, #m3, #newMc, #arr, .yr, .cap", { autoAlpha: 0 });
gsap.set("#c1", { autoAlpha: 1 });
gsap.set(".toggle", { autoAlpha: 0, scale: 0.8 });
gsap.set(".toggle span:nth-of-type(1)", { color: "#ffffff" });
gsap.set(".toggle span:nth-of-type(2)", { color: "#52525b" });
gsap.set("#col", { x: 388, scale: 1.5, height: 516 });
tl.to(".spin", { rotation: 360 * 24, duration: 30, ease: "none" }, 0);

// Bars 0-2. The request, large; then the work it starts.
gone("#c1", bar(2) - 0.14, 0.14);
tl.fromTo("#comp", { y: -190 }, { y: 0, duration: 0.55, ease: "expo.inOut" }, bar(1) - 0.05);
arrive("#ask", bar(1) + 0.1);
arrive("#work", bar(1) + 0.35);

// Bars 2-4. The chat steps aside and the page appears beside it.
const split = { duration: 0.75, ease: "expo.inOut" };
tl.to("#pChat", { width: 620, ...split }, 3.35).to("#col", { x: 0, scale: 1, height: 764, ...split }, 3.35).to("#pWeb", { left: 620, ...split }, 3.35);
caption("#c2", bar(2));
gone("#c2", bar(4) - 0.29, 0.14);
gone("#work", 4.0);
arrive("#say", 4.15);
arrive("#a1", 4.3);
tl.to(".toggle", { autoAlpha: 1, scale: 1, duration: 0.45, ease: "back.out(1.6)" }, 4.35);
arrive("#a2", 4.75);
click("#curB", bar(3), 260, 240);
flip("#pg1", bar(3));
arrive("#a3", bar(3) + 0.35);

// Bars 4-7. The other two panes open, and the camera visits each.
tl.to("#pWeb", { height: 470, ...split }, bar(4) - 0.35)
  .to("#pPc", { top: 470, ...split }, bar(4) - 0.35)
  .to("#pMail", { top: 470, ...split }, bar(4) - 0.29);
tl.to("#cam", { x: -946, y: -712, scale: 1.75, duration: 0.8, ease: "expo.inOut" }, bar(4));
caption("#c3", bar(4) - 0.1, bar(5.5));
click("#curR", 8.9, 300, 260);
flip("#pg2", 8.9);
tl.to("#cam", { x: -1360, duration: 0.65, ease: "expo.inOut" }, bar(5.5) - 0.3);
caption("#c4", bar(5.5), 12.45);
tl.to(".rest", { y: 104, duration: 0.4, ease: "expo.out" }, 10.5);
arrive("#mNew", 10.5);
arrive("#reply", 10.95);
tl.to("#send", { scale: 0.9, duration: 0.08 }, 12.0).to("#send", { scale: 1, duration: 0.2 }, 12.08);
gone("#reply", 12.12, 0.2);

// Bars 6.5-9. Start the tests, quit the app, and the work goes on under an empty desktop.
tl.to("#cam", { x: 0, y: 0, scale: 1, duration: 0.7, ease: "expo.inOut" }, 12.25);
caption("#c5", 12.45, 14.95);
arrive("#card", 12.6);
click("#curY", 13.6, 200, 170);
gone("#card", 13.7, 0.12);
arrive("#run", 13.8);
click("#curQ", QUIT, 420, 360);
tl.to("#win", { scale: 0.05, autoAlpha: 0, duration: 0.5, ease: "power3.in" }, QUIT + 0.08);
tl.to("#dot", { autoAlpha: 0, duration: 0.15 }, QUIT + 0.55);
arrive("#task", 14.95);
gone("#task", REOPEN - 0.14, 0.14);

// Bar 9. Open it again: finished.
click("#curO", REOPEN, 260, -200);
tl.set("#run", { autoAlpha: 0 }, REOPEN - 0.1).set("#pass", { autoAlpha: 1, y: 0 }, REOPEN - 0.1);
tl.to("#dot", { autoAlpha: 1, duration: 0.1 }, REOPEN);
tl.to("#win", { scale: 1, autoAlpha: 1, duration: 0.55, ease: "expo.out" }, REOPEN + 0.05);
caption("#c6", REOPEN, bar(10));

// Bars 10-12.5. The same question, answered from Slack.
tl.fromTo("#slackScene", { autoAlpha: 1, y: 960 }, { y: 0, duration: 0.6, ease: "expo.inOut", immediateRender: false }, bar(10) - 0.3);
caption("#c7", bar(10), bar(12.5));
// The list is bottom-aligned, so earlier messages ride up as later ones take their place.
gsap.set("#m3", { display: "none" });
arrive("#m1", bar(10) + 0.75);
arrive("#m2", bar(10) + 1.6);
click("#curS", 21.8, 110, 80);
tl.set("#slackYes", { backgroundColor: "#dedbdf" }, 21.8);
tl.set("#m3", { display: "flex" }, 22.15);
arrive("#m3", 22.15);

// Bars 12.5-14. A server joins the list.
tl.fromTo("#server", { autoAlpha: 1, x: 1920 }, { x: 0, duration: 0.45, ease: "expo.inOut", immediateRender: false }, bar(12.5) - 0.25);
caption("#c8", bar(12.5));
tl.to("#arr", { autoAlpha: 1, duration: 0.2 }, 24.6);
tl.fromTo("#newMc", { autoAlpha: 0, scale: 0.92 }, { autoAlpha: 1, scale: 1, duration: 0.45, ease: "back.out(1.5)" }, 24.75);

// Bars 14-16.
tl.to("#end", { autoAlpha: 1, duration: 0.25, ease: "power1.inOut" }, bar(14) - 0.1);
tl.fromTo("#mark, #name", { y: 60, opacity: 0 }, { y: 0, opacity: 1, duration: 0.55, stagger: 0.06, ease: "expo.out" }, bar(14));
tl.fromTo("#tag, #url", { opacity: 0 }, { opacity: 1, duration: 0.4, stagger: 0.25 }, bar(14) + 0.45);

tl.eventCallback("onUpdate", () => draw(tl.time()));
tl.set({}, {}, 30);
draw(0);
