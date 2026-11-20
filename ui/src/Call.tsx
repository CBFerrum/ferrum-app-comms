// The call itself (Ferrum docs/plan/collaboration.md, C4): LiveKit's tiles, control bar and audio, composed as its
// VideoConference prefab composes them, with a raised hand, reactions and a choice of layout of Comms' own. Hands and
// reactions are small JSON messages on LiveKit's data channel between the people in the call; no server keeps them.
// Who sent one is always the identity LiveKit gives, never what the message says, and nothing received is shown but a
// palette emoji and names LiveKit gave (lib/meet.ts holds the rules and their tests).

import {
  Chat,
  ConnectionStateToast,
  ControlBar,
  CarouselLayout,
  FocusLayout,
  FocusLayoutContainer,
  GridLayout,
  LayoutContextProvider,
  ParticipantTile,
  RoomAudioRenderer,
  isTrackReference,
  useCreateLayoutContext,
  usePinnedTracks,
  useRoomContext,
  useSpeakingParticipants,
  useTracks,
} from "@livekit/components-react";
import { RoomEvent, Track, type RemoteParticipant } from "livekit-client";
import { Hand, LayoutGrid, SmilePlus } from "lucide-react";
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Button, DropdownMenu, DropdownMenuContent, DropdownMenuRadioGroup, DropdownMenuRadioItem, DropdownMenuTrigger } from "@ferrum/kit/primitives";
import { t as tr, isolate } from "@ferrum/client";
import {
  HAND_REPEAT_MS,
  HAND_TOPIC,
  PALETTE,
  REACTION_TOPIC,
  acceptReaction,
  handMessage,
  hands,
  pruneHands,
  raisedOrder,
  reactionMessage,
  savedLayout,
  saveLayout,
  stageFor,
  type Hands,
  type Layout,
} from "./lib/meet";

/** A name for a person in the call, as LiveKit knows them. */
export function useNameOf() {
  const room = useRoomContext();
  return useCallback(
    (identity: string) => (identity === room.localParticipant.identity ? tr("You") : room.remoteParticipants.get(identity)?.name || tr("Someone")),
    [room],
  );
}

interface HandsValue {
  /** Identities with a hand up, the first raised first. */
  order: string[];
  /** Whether this person's own hand is up. */
  up: boolean;
  toggle: () => void;
}
const HandsContext = createContext<HandsValue | null>(null);

/** Raised hands in the call, for the strip, the People panel and the button. Without a call around it: none. */
export const useHands = () => useContext(HandsContext);

/** Keeps the hands of the room (and this person's own): sent when it changes, again every 20 seconds while up and
 *  whenever someone joins, so that a late joiner sees it. */
export function HandsProvider({ children }: { children: ReactNode }) {
  const room = useRoomContext();
  const [heard, setHeard] = useState<Hands>(new Map());
  const [mine, setMine] = useState<number | null>(null);
  const [said, setSaid] = useState("");
  const nameOf = useNameOf();
  const before = useRef<string[]>([]);
  const send = useCallback((payload: ReturnType<typeof handMessage>) => void room.localParticipant.publishData(payload, { reliable: true, topic: HAND_TOPIC }).catch(() => undefined), [room]);

  useEffect(() => {
    const onData = (payload: Uint8Array, from?: RemoteParticipant, _kind?: unknown, topic?: string) => {
      if (topic === HAND_TOPIC && from) setHeard((s) => hands(s, payload, from.identity, Date.now()));
    };
    const onLeft = (p: RemoteParticipant) => setHeard((s) => hands(s, null, p.identity, Date.now()));
    room.on(RoomEvent.DataReceived, onData).on(RoomEvent.ParticipantDisconnected, onLeft);
    const sweep = setInterval(() => setHeard((s) => pruneHands(s, Date.now())), 5_000);
    return () => {
      room.off(RoomEvent.DataReceived, onData).off(RoomEvent.ParticipantDisconnected, onLeft);
      clearInterval(sweep);
    };
  }, [room]);

  useEffect(() => {
    if (mine === null) return;
    const again = () => send(handMessage(true, mine));
    again();
    const every = setInterval(again, HAND_REPEAT_MS);
    room.on(RoomEvent.ParticipantConnected, again);
    return () => {
      clearInterval(every);
      room.off(RoomEvent.ParticipantConnected, again);
    };
  }, [mine, room, send]);

  const everyone = useMemo<Hands>(() => {
    const all = new Map(heard);
    if (mine !== null) all.set(room.localParticipant.identity, { at: mine, seen: Date.now() });
    return all;
  }, [heard, mine, room]);
  const order = raisedOrder(everyone);

  // Each raise is announced once, to those who cannot see the strip.
  useEffect(() => {
    const fresh = order.find((who) => !before.current.includes(who) && who !== room.localParticipant.identity);
    before.current = order;
    if (fresh) setSaid(tr("{name} raised their hand", { name: nameOf(fresh) }));
  }, [order.join("|")]); // eslint-disable-line react-hooks/exhaustive-deps

  const value = useMemo<HandsValue>(
    () => ({
      order,
      up: mine !== null,
      toggle: () => {
        if (mine === null) setMine(Date.now());
        else {
          setMine(null);
          send(handMessage(false, 0));
        }
      },
    }),
    [order.join("|"), mine, send], // eslint-disable-line react-hooks/exhaustive-deps
  );
  return (
    <HandsContext.Provider value={value}>
      {children}
      <p className="sr-only" role="status">
        {isolate(said)}
      </p>
    </HandsContext.Provider>
  );
}

/** "Raised hands: Ana, Bo", in the order they went up. */
function HandsStrip() {
  const hands = useHands();
  const nameOf = useNameOf();
  if (!hands?.order.length) return null;
  return (
    <div className="flex flex-wrap items-center gap-2 border-b px-3 py-1 text-xs">
      <Hand className="size-3.5" aria-hidden />
      <span className="font-medium">{tr("Raised hands")}</span>
      <ul className="flex flex-wrap gap-2" aria-label={tr("Raised hands")}>
        {hands.order.map((who) => (
          <li key={who}>{isolate(nameOf(who))}</li>
        ))}
      </ul>
    </div>
  );
}

interface Shown {
  key: number;
  who: string;
  emoji: string;
}
const SHOWN_MS = 3_000;
const MAX_SHOWN = 8;
const SEND_EVERY_MS = 1_000;

/** Reactions: shown with the sender's name for three seconds in a corner stack, at most eight, oldest dropped. */
function Reactions({ sent }: { sent: Shown | null }) {
  const room = useRoomContext();
  const nameOf = useNameOf();
  const [shown, setShown] = useState<Shown[]>([]);
  const [said, setSaid] = useState("");
  const n = useRef(0);
  const show = useCallback(
    (who: string, emoji: string) => {
      const item = { key: n.current++, who, emoji };
      setShown((s) => [...s, item].slice(-MAX_SHOWN));
      setSaid(tr("{name} reacted {emoji}", { name: nameOf(who), emoji }));
      setTimeout(() => setShown((s) => s.filter((x) => x.key !== item.key)), SHOWN_MS);
    },
    [nameOf],
  );
  useEffect(() => {
    const onData = (payload: Uint8Array, from?: RemoteParticipant, _kind?: unknown, topic?: string) => {
      const emoji = topic === REACTION_TOPIC && from ? acceptReaction(payload) : null;
      if (emoji && from) show(from.identity, emoji);
    };
    room.on(RoomEvent.DataReceived, onData);
    return () => void room.off(RoomEvent.DataReceived, onData);
  }, [room, show]);
  useEffect(() => {
    if (sent) show(sent.who, sent.emoji);
  }, [sent]); // eslint-disable-line react-hooks/exhaustive-deps
  return (
    <>
      <ul className="pointer-events-none absolute bottom-24 start-3 z-20 grid gap-1" aria-hidden>
        {shown.map((s) => (
          <li key={s.key} className="rounded bg-black/70 px-2 py-1 text-sm text-white">
            <span aria-hidden>{s.emoji}</span> {isolate(nameOf(s.who))}
          </li>
        ))}
      </ul>
      <p className="sr-only" role="status">
        {isolate(said)}
      </p>
    </>
  );
}

const sameTile = (a: { participant: { identity: string }; source: unknown }, b: { participant: { identity: string }; source: unknown }) =>
  a.participant.identity === b.participant.identity && a.source === b.source;

/** The stage: the grid or one tile in focus, LiveKit's control bar, and Comms' hand, reactions and layout buttons. */
export function Call() {
  const room = useRoomContext();
  const hands = useHands();
  const [layout, setLayout] = useState<Layout>(savedLayout);
  const [widget, setWidget] = useState<{ showChat?: boolean }>({});
  const [sent, setSent] = useState<Shown | null>(null);
  const [cooling, setCooling] = useState(false);
  const layoutContext = useCreateLayoutContext();
  const tracks = useTracks(
    [
      { source: Track.Source.Camera, withPlaceholder: true },
      { source: Track.Source.ScreenShare, withPlaceholder: false },
    ],
    { updateOnlyOn: [RoomEvent.ActiveSpeakersChanged], onlySubscribed: false },
  );
  const pinned = usePinnedTracks(layoutContext)?.[0];
  const speaking = useSpeakingParticipants();
  const [spoke, setSpoke] = useState<string | null>(null);
  const latest = speaking[0]?.identity;
  useEffect(() => {
    if (latest) setSpoke(latest);
  }, [latest]);

  const screen = tracks.find((t) => isTrackReference(t) && t.source === Track.Source.ScreenShare && t.publication.isSubscribed);
  const tileId = (t: { participant: { identity: string }; source: unknown } | undefined) => (t ? `${t.participant.identity}/${String(t.source)}` : null);
  const stage = stageFor(layout, { screen: tileId(screen), pinned: tileId(pinned), speaker: spoke ? `${spoke}/${Track.Source.Camera}` : null });
  const focus = stage.focus ? tracks.find((t) => tileId(t) === stage.focus) : undefined;
  const choose = (l: string) => {
    setLayout(l as Layout);
    saveLayout(l as Layout);
  };
  const react = (emoji: string) => {
    if (cooling) return;
    setCooling(true);
    setTimeout(() => setCooling(false), SEND_EVERY_MS);
    setSent({ key: Date.now(), who: room.localParticipant.identity, emoji });
    void room.localParticipant.publishData(reactionMessage(emoji), { reliable: true, topic: REACTION_TOPIC }).catch(() => undefined);
  };
  const names: Record<Layout, string> = { auto: tr("Automatic"), grid: tr("Grid"), speaker: tr("Speaker") };

  return (
    <div className="lk-video-conference relative">
      <LayoutContextProvider value={layoutContext} onWidgetChange={(w) => setWidget(w)}>
        <div className="lk-video-conference-inner">
          <HandsStrip />
          {focus ? (
            <div className="lk-focus-layout-wrapper">
              <FocusLayoutContainer>
                <CarouselLayout tracks={tracks.filter((t) => !sameTile(t, focus))}>
                  <ParticipantTile />
                </CarouselLayout>
                <FocusLayout trackRef={focus} />
              </FocusLayoutContainer>
            </div>
          ) : (
            <div className="lk-grid-layout-wrapper">
              <GridLayout tracks={tracks}>
                <ParticipantTile />
              </GridLayout>
            </div>
          )}
          <ControlBar controls={{ chat: true }} />
          <div className="flex flex-wrap items-center justify-center gap-1 px-2 pb-2" role="group" aria-label={tr("Hand, reactions and layout")}>
            <Button size="xs" variant={hands?.up ? "default" : "outline"} aria-pressed={!!hands?.up} disabled={!hands} onClick={() => hands?.toggle()}>
              <Hand className="size-3.5" aria-hidden /> <span className="hidden sm:inline">{hands?.up ? tr("Lower hand") : tr("Raise hand")}</span>
              <span className="sm:hidden sr-only">{tr("Raise hand")}</span>
            </Button>
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button size="xs" variant="outline" disabled={cooling} aria-label={tr("React")}>
                  <SmilePlus className="size-3.5" aria-hidden /> <span className="hidden sm:inline">{tr("React")}</span>
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="center" className="flex gap-1 p-1">
                {PALETTE.map((e) => (
                  <Button key={e} size="icon-sm" variant="ghost" aria-label={tr("React with {emoji}", { emoji: e })} onClick={() => react(e)}>
                    <span aria-hidden>{e}</span>
                  </Button>
                ))}
              </DropdownMenuContent>
            </DropdownMenu>
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button size="xs" variant="outline" aria-label={tr("Layout: {name}", { name: names[layout] })}>
                  <LayoutGrid className="size-3.5" aria-hidden /> <span className="hidden sm:inline">{tr("Layout")}</span>
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="center">
                <DropdownMenuRadioGroup value={layout} onValueChange={choose}>
                  {(Object.keys(names) as Layout[]).map((l) => (
                    <DropdownMenuRadioItem key={l} value={l}>
                      {names[l]}
                    </DropdownMenuRadioItem>
                  ))}
                </DropdownMenuRadioGroup>
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
        </div>
        <Chat style={{ display: widget.showChat ? "grid" : "none" }} />
      </LayoutContextProvider>
      <Reactions sent={sent} />
      <RoomAudioRenderer />
      <ConnectionStateToast />
    </div>
  );
}
