import { AArrowUp, AtSign, Bell, ChevronDown, CircleHelp, Ellipsis, Files, Hash, Headphones, House, MessageSquareText, MessagesSquare, Mic, Plus, Search, SendHorizontal, Smile, UserRound } from "lucide-react";
import { PlaybackButton } from "@/components/landing/PlaybackButton";
import { Pointer } from "@/components/landing/Pointer";
import type { LandingLocale } from "@/lib/locale";
import { useSteps } from "@/lib/useSteps";
import "../../../film/slack.css";

function SlackMark() {
  return (
    <svg viewBox="0 0 24 24">
      <path fill="#E01E5A" d="M5.042 15.165a2.528 2.528 0 0 1-2.52 2.523A2.528 2.528 0 0 1 0 15.165a2.527 2.527 0 0 1 2.522-2.52h2.52v2.52zM6.313 15.165a2.527 2.527 0 0 1 2.521-2.52 2.527 2.527 0 0 1 2.521 2.52v6.313A2.528 2.528 0 0 1 8.834 24a2.528 2.528 0 0 1-2.521-2.522v-6.313z" />
      <path fill="#36C5F0" d="M8.834 5.042a2.528 2.528 0 0 1-2.521-2.52A2.528 2.528 0 0 1 8.834 0a2.528 2.528 0 0 1 2.521 2.522v2.52H8.834zM8.834 6.313a2.528 2.528 0 0 1 2.521 2.521 2.528 2.528 0 0 1-2.521 2.521H2.522A2.528 2.528 0 0 1 0 8.834a2.528 2.528 0 0 1 2.522-2.521h6.312z" />
      <path fill="#2EB67D" d="M18.956 8.834a2.528 2.528 0 0 1 2.522-2.521A2.528 2.528 0 0 1 24 8.834a2.528 2.528 0 0 1-2.522 2.521h-2.522V8.834zM17.688 8.834a2.528 2.528 0 0 1-2.523 2.521 2.527 2.527 0 0 1-2.52-2.521V2.522A2.527 2.527 0 0 1 15.165 0a2.528 2.528 0 0 1 2.523 2.522v6.312z" />
      <path fill="#ECB22E" d="M15.165 18.956a2.528 2.528 0 0 1 2.523 2.522A2.528 2.528 0 0 1 15.165 24a2.527 2.527 0 0 1-2.52-2.522v-2.522h2.52zM15.165 17.688a2.527 2.527 0 0 1-2.52-2.523 2.526 2.526 0 0 1 2.52-2.52h6.313A2.527 2.527 0 0 1 24 15.165a2.528 2.528 0 0 1-2.522 2.523h-6.313z" />
    </svg>
  );
}

const RAIL = [[House, "Home"], [MessagesSquare, "DMs"], [Bell, "Activity"], [Files, "Files"], [Ellipsis, "More"]] as const;
// ask, started, question, pointer on Yes, pressed, finished
const STEPS = [1300, 1500, 1500, 900, 900, 4200];

export function SlackStage({ basePath, locale }: { readonly basePath: string; readonly locale: LandingLocale }) {
  const t = locale.features.supervisor;
  const { ref, step, playing, toggle } = useSteps<HTMLDivElement>(STEPS);
  const icon = `${basePath}ferryx-icon-64.webp`;
  const messages = [
    { app: false, time: "10:02 AM", text: t.ask, from: 0 },
    { app: true, time: "10:02 AM", text: t.started, from: 1 },
    { app: true, time: "10:09 AM", text: t.question, from: 2, options: t.options },
    { app: true, time: "10:11 AM", text: t.finished, from: 5 },
  ];
  return (
    <div>
      <div ref={ref} aria-hidden="true" className="slack h-[36rem] rounded-xl shadow-window">
        <div className="slack-top">
          <span className="slack-lights"><i style={{ background: "#ff5f57" }} /><i style={{ background: "#febc2e" }} /><i style={{ background: "#28c840" }} /></span>
          <span className="slack-search"><Search />Search Acme</span>
          <CircleHelp />
        </div>
        <div className="slack-body">
          <div className="slack-rail">
            <span className="slack-ws"><SlackMark /></span>
            {RAIL.map(([Icon, name]) => <p key={name} className={name === "Home" ? "on" : ""}><i><Icon /></i>{name}</p>)}
          </div>
          <div className="slack-side">
            <h4>Acme<ChevronDown /></h4>
            <p><MessageSquareText />Threads</p>
            <p><SendHorizontal />Drafts &amp; sent</p>
            <p className="head"><ChevronDown />Channels</p>
            {["general", "website", "design"].map((name) => <p key={name} className={name === "website" ? "on" : ""}><Hash />{name}</p>)}
            <p className="head"><ChevronDown />Apps</p>
            <p><img src={icon} alt="" width={20} height={20} loading="lazy" />Ferryx</p>
          </div>
          <div className="slack-main">
            <div className="slack-head"><Hash />website<span className="pill"><UserRound />12</span><span className="pill"><Headphones /><ChevronDown /></span></div>
            <div className="slack-list">
              {messages.filter((message) => step >= message.from).map((message) => (
                <div key={message.from} className="slack-msg scene-in">
                  {message.app ? <img className="slack-av" src={icon} alt="" width={36} height={36} loading="lazy" /> : <span className="slack-av">D</span>}
                  <div>
                    <p className="by"><b>{message.app ? "Ferryx" : "Dana"}</b>{message.app && <em>APP</em>}<time>{message.time}</time></p>
                    <p>{!message.app && <><span className="at">@Ferryx</span>{" "}</>}{message.text}</p>
                    {message.options && (
                      <p className="slack-btns">
                        {message.options.map((option, i) => (
                          <span key={option} className={i === 0 && step >= 4 ? "pressed" : ""}>{option}{i === 0 && <Pointer at={step === 3 || step === 4} pressed={step === 4} from="translate(160px, 90px)" />}</span>
                        ))}
                      </p>
                    )}
                  </div>
                </div>
              ))}
            </div>
            <div className="slack-box"><p>Message #website</p><div><Plus /><AArrowUp /><Smile /><AtSign /><Mic /><SendHorizontal /></div></div>
          </div>
        </div>
      </div>
      <div className="mt-3 flex justify-end"><PlaybackButton playing={playing} labels={locale.scene} onToggle={toggle} /></div>
    </div>
  );
}
