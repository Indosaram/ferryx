import { type NavigationProp, useNavigation } from "@react-navigation/native";
import { type ComponentType, type ReactNode, useState } from "react";
import { StyleSheet, View } from "react-native";

import {
  Button,
  EmptyState,
  ErrorNote,
  haptic,
  Icon,
  IconButton,
  type IconName,
  List,
  Loading,
  type MenuAction,
  MenuButton,
  QuestionCard,
  Row,
  RowGroup,
  space,
  Status,
  SwitchRow,
  T3CODE_NOTICE,
  Text,
  TextField,
  type,
  useTheme,
} from "..";
import { icons } from "../icons";
import type { ColorName } from "../theme/palette";
import type { TypeName } from "../tokens";
import type { GalleryParams } from "./GalleryApp";
import { sampleThemes } from "./sampleThemes";

const nothing = () => {};

function Block({ title, children }: { title?: string; children: ReactNode }) {
  return (
    <View style={styles.block}>
      {title ? (
        <Text variant="caption" color="textSecondary" style={styles.blockTitle}>
          {title}
        </Text>
      ) : null}
      <View style={styles.blockContent}>{children}</View>
    </View>
  );
}

function TypePage() {
  return (
    <>
      <Block>
        {(Object.keys(type) as TypeName[]).map(variant => (
          <Text key={variant} variant={variant}>
            Ferryx connects 컴퓨터와 휴대폰
          </Text>
        ))}
      </Block>
      <Block title="Korean words stay whole">
        <Text>
          에이전트가 테스트를 실행하고 있습니다. 저장소의 변경사항을(README.md) 확인한 다음 배포할지 결정해 주세요. 작업 3개가 남았습니다.
        </Text>
        <Text variant="secondary" color="textSecondary">
          네트워크가 끊어져도 입력하던 메시지는 그대로 남아 있으며, 연결되면 자동으로 전송됩니다.
        </Text>
        <Text variant="title">오늘 진행한 작업을 한눈에 볼 수 있게 정리했습니다</Text>
      </Block>
    </>
  );
}

const SWATCHES: ColorName[] = ["screen", "surface", "raised", "control", "userBubble", "border", "inputBorder", "primary", "danger"];
const INKS: ColorName[] = ["text", "textSecondary", "textTertiary", "link", "code", "danger", "working", "warning", "success"];

function ColorsPage() {
  const { colors } = useTheme();
  return (
    <>
      <Block title="Fills">
        <View style={styles.swatches}>
          {SWATCHES.map(name => (
            <View key={name} style={styles.swatch}>
              <View style={[styles.color, { backgroundColor: colors[name], borderColor: colors.inputBorder }]} />
              <Text variant="caption">{name}</Text>
            </View>
          ))}
        </View>
      </Block>
      <Block title="Text">
        {INKS.map(name => (
          <Text key={name} color={name}>
            {name} 글자색
          </Text>
        ))}
      </Block>
      <Block title="Icons">
        <View style={styles.wrap}>
          {(Object.keys(icons) as IconName[]).map(name => (
            <Icon key={name} name={name} label={name} />
          ))}
        </View>
      </Block>
    </>
  );
}

function ButtonsPage() {
  const [busy, setBusy] = useState(false);
  const [count, setCount] = useState(0);
  return (
    <>
      <Block title={`Pressed ${count} times`}>
        <Button kind="primary" label="Start session" onPress={() => setCount(count + 1)} />
        <Button label="View details" onPress={() => setCount(count + 1)} />
        <Button kind="plain" label="Not now" onPress={() => setCount(count + 1)} />
        <Button kind="destructive" label="Delete worktree" onPress={() => setCount(count + 1)} />
      </Block>
      <Block title="With an icon, busy, disabled">
        <Button kind="primary" icon="add" label="새 세션 시작" onPress={nothing} />
        <Button kind="primary" label={busy ? "Press the one below" : "Connect"} busy={busy} onPress={() => setBusy(true)} />
        <Button label={busy ? "Stop waiting" : "연결 다시 시도"} busy={!busy} onPress={() => setBusy(false)} />
        <Button kind="primary" label="보내기" disabled onPress={nothing} />
        <Button label="Send" disabled onPress={nothing} />
      </Block>
      <Block title="Wide, long label">
        <Button wide kind="primary" label="이 컴퓨터에서 새 작업공간을 만들고 에이전트 실행하기" onPress={nothing} />
        <Button wide label="Cancel" onPress={nothing} />
      </Block>
      <Block title="Icon buttons">
        <View style={styles.wrap}>
          <IconButton icon="refresh" label="Refresh" onPress={nothing} />
          <IconButton icon="add" label="Add" color="link" onPress={nothing} />
          <IconButton icon="delete" label="Delete" color="danger" onPress={nothing} />
          <IconButton icon="search" label="Search" disabled onPress={nothing} />
        </View>
      </Block>
    </>
  );
}

const sessionMenu: MenuAction[] = [
  { label: "Rename", icon: "edit", onSelect: nothing },
  { label: "Pin", icon: "pin", onSelect: nothing },
  { label: "Close session", icon: "close", destructive: true, onSelect: nothing },
];

function RowsPage() {
  const [alerts, setAlerts] = useState(true);
  const [sounds, setSounds] = useState(false);
  const [choice, setChoice] = useState(0);
  return (
    <>
      <RowGroup title="Sessions" footer="Press and hold a session for more.">
        <Row
          testID="row-menu"
          overline="ferryx"
          title="모바일 앱 화면 전환이 자연스러운지 확인하고 어색한 부분 고치기"
          detail="feat/native-app"
          status={{ kind: "working", label: "Working" }}
          onPress={nothing}
          menu={sessionMenu}
        />
        <Row overline="mahoquot" title="Fix the flaky login test" value="3m" status={{ kind: "waiting", label: "Approval" }} onPress={nothing} />
        <Row overline="site" title="배포 스크립트 정리" value="어제" status={{ kind: "done", label: "Done" }} onPress={nothing} />
        <Row overline="site" title="Update dependencies" value="Mon" status={{ kind: "failed", label: "Failed" }} onPress={nothing} />
      </RowGroup>
      <RowGroup title="Settings">
        <Row icon="computer" title="Computers" value="3" opens onPress={nothing} />
        <Row icon="notifications" title="알림" detail="에이전트가 답을 기다리거나 작업을 끝냈을 때 알려 줍니다." opens onPress={nothing} />
        <Row icon="lock" title="Unavailable setting" value="Off" disabled opens onPress={nothing} />
        <Row icon="document" title="Version" value="2.0.0" />
        <Row icon="delete" title="Sign out of this phone" destructive onPress={nothing} />
      </RowGroup>
      <RowGroup title="Switches">
        <SwitchRow testID="switch-alerts" icon="notifications" title="Alerts" detail="잠금 화면에도 표시합니다." on={alerts} onChange={setAlerts} />
        <SwitchRow title="Sounds" on={sounds} onChange={setSounds} />
        <SwitchRow title="On, disabled" on disabled onChange={nothing} />
      </RowGroup>
      <RowGroup title="One of several">
        {["Always", "Only on Wi-Fi", "Never"].map((title, index) => (
          <Row
            key={title}
            title={title}
            selected={choice === index}
            onPress={() => {
              haptic("select");
              setChoice(index);
            }}
          />
        ))}
      </RowGroup>
    </>
  );
}

function ListPage() {
  const [items, setItems] = useState(() => Array.from({ length: 300 }, (_, index) => index));
  const [refreshing, setRefreshing] = useState(false);
  return (
    <List
      testID="list"
      data={items}
      keyOf={String}
      estimatedItemSize={88}
      refreshing={refreshing}
      onRefresh={() => {
        setRefreshing(true);
        // A real refresh ends when the computer answers.
        setTimeout(() => {
          setItems(current => [current.length, ...current]);
          setRefreshing(false);
        }, 800);
      }}
      renderItem={index => (
        <Row
          overline={index % 3 ? "ferryx" : "서버 저장소"}
          title={index % 4 ? `Session ${index}` : `${index}번 세션: 긴 제목이 두 줄로 넘어가도 단어가 중간에서 잘리지 않습니다`}
          value={`${index}m`}
          onPress={nothing}
        />
      )}
    />
  );
}

function MenusPage() {
  const [sort, setSort] = useState("Recent");
  const [last, setLast] = useState("Nothing chosen");
  const pick = (label: string) => () => setLast(label);
  return (
    <>
      <Block title={last}>
        <View style={styles.wrap}>
          <MenuButton
            testID="menu-actions"
            label="Session actions"
            actions={[
              { label: "Rename", icon: "edit", onSelect: pick("Rename") },
              { label: "링크 복사", icon: "copy", onSelect: pick("링크 복사") },
              { label: "Share", icon: "link", disabled: true, onSelect: pick("Share") },
              { label: "Delete", icon: "delete", destructive: true, onSelect: pick("Delete") },
            ]}
          />
          <MenuButton
            testID="menu-sort"
            icon="expand"
            label="Sort"
            actions={["Recent", "Name", "Computer"].map(label => ({ label, selected: sort === label, onSelect: () => setSort(label) }))}
          />
        </View>
      </Block>
      <RowGroup title="Press and hold" footer={`Sorted by ${sort.toLowerCase()}`}>
        <Row
          testID="menu-row"
          title="길게 누르면 메뉴가 열립니다"
          detail="A tap still opens the row."
          onPress={pick("Row opened")}
          menu={[
            { label: "Pin", icon: "pin", onSelect: pick("Pin") },
            { label: "Delete", icon: "delete", destructive: true, onSelect: pick("Delete") },
          ]}
        />
      </RowGroup>
    </>
  );
}

function SheetsPage() {
  const navigation = useNavigation<NavigationProp<GalleryParams>>();
  return (
    <RowGroup footer="Drag a sheet down, use the back gesture or press Close.">
      <Row testID="sheet-fit" title="As tall as its content" onPress={() => navigation.navigate("FitSheet")} />
      <Row testID="sheet-detents" title="Half, then full height" onPress={() => navigation.navigate("DetentSheet")} />
      <Row testID="sheet-field" title="With a text field" onPress={() => navigation.navigate("FieldSheet")} />
    </RowGroup>
  );
}

function QuestionsPage() {
  const [answer, setAnswer] = useState<{ choice: number; state: "sending" | "sent" }>();
  return (
    <View style={styles.cards}>
      <QuestionCard
        from="모바일 앱 정리"
        question="테스트가 두 개 실패했습니다. 어떻게 할까요?"
        detail="로그인 화면과 알림 설정에서 실패했고, 둘 다 이번 변경과 관련이 있습니다."
        choices={[
          "실패한 테스트를 고친 다음 전체 테스트를 다시 실행하고 결과를 알려 주기",
          "이번 변경을 되돌리기",
          "Leave it and continue with the next task",
        ]}
        recommended={0}
        answer={answer}
        onAnswer={choice => setAnswer({ choice, state: "sending" })}
      />
      <Block>
        <Button
          label={answer?.state === "sending" ? "Finish sending" : "Ask again"}
          disabled={!answer}
          onPress={() => setAnswer(answer?.state === "sending" ? { ...answer, state: "sent" } : undefined)}
        />
      </Block>
      <QuestionCard question="Run the migration now?" choices={["Yes", "No"]} onAnswer={nothing} />
      <QuestionCard question="Sending an answer" choices={["Yes", "No"]} answer={{ choice: 1, state: "sending" }} onAnswer={nothing} />
      <QuestionCard question="답을 보냈습니다" choices={["예", "아니요"]} recommended={0} answer={{ choice: 0, state: "sent" }} onAnswer={nothing} />
    </View>
  );
}

function FieldsPage() {
  const [name, setName] = useState("");
  return (
    <View style={styles.cards}>
      <TextField testID="field-name" label="Name" placeholder="mobile-fixes" value={name} onChangeText={setName} help="작업공간 이름은 나중에 바꿀 수 있습니다." />
      <TextField label="Pairing code" defaultValue="123-45" error="This code is too short. It has 8 digits." keyboardType="number-pad" />
      <TextField label="Password" defaultValue="correct horse" secureTextEntry autoCapitalize="none" />
      <TextField label="Disabled" defaultValue="바꿀 수 없는 값" disabled />
      <TextField label="Command" defaultValue="bun run test --filter ui" code autoCapitalize="none" autoCorrect={false} />
      <TextField testID="field-message" label="Message" placeholder="메시지 쓰기" multiline />
      <TextField testID="field-last" label="Last field, behind the keyboard" placeholder="Stays visible while typing" />
    </View>
  );
}

function FeedbackPage() {
  const [failed, setFailed] = useState(true);
  return (
    <>
      <Block title="Loading">
        <View style={styles.preview}>
          <Loading label="Loading sessions" />
        </View>
        <View style={styles.preview}>
          <Loading
            label="세션 불러오는 중"
            slow={{ message: "세션을 불러오는 데 평소보다 오래 걸리고 있습니다.", onRetry: nothing }}
          />
        </View>
      </Block>
      <RowGroup title="More still loading below a list">
        <Row title="ferryx" value="2" onPress={nothing} />
      </RowGroup>
      <Loading inline label="Loading more" />
      <View style={styles.cards}>
        {failed ? (
          <ErrorNote
            message="작업용 컴퓨터에 연결할 수 없습니다. 컴퓨터가 켜져 있고 인터넷에 연결되어 있는지 확인해 주세요."
            action={{ label: "Try again", onPress: () => setFailed(false) }}
          />
        ) : (
          <Block>
            <Button label="Show the error again" onPress={() => setFailed(true)} />
          </Block>
        )}
        <ErrorNote message="This message was not sent." />
      </View>
      <EmptyState title="아직 세션이 없습니다" message="컴퓨터에서 에이전트를 시작하면 여기에 표시됩니다." action={{ label: "Start session", onPress: nothing }} />
      <Block title="Status">
        <View style={styles.wrap}>
          <Status kind="working" label="Working" />
          <Status kind="waiting" label="Approval" />
          <Status kind="done" label="Done" />
          <Status kind="failed" label="Failed" />
          <Status kind="offline" label="Offline" />
        </View>
      </Block>
      <Block title="Haptics">
        <View style={styles.wrap}>
          {(["select", "commit", "success", "warning", "error"] as const).map(kind => (
            <Button key={kind} label={kind} onPress={() => haptic(kind)} />
          ))}
        </View>
      </Block>
    </>
  );
}

function ThemePage() {
  const theme = useTheme();
  const [source, setSource] = useState("");
  const [error, setError] = useState<string>();
  const load = (text: string) => {
    const result = theme.importTheme(text);
    setError(result.ok ? undefined : result.message);
    haptic(result.ok ? "success" : "error");
  };
  return (
    <>
      <RowGroup title="Current theme" footer={theme.document && !theme.document.variants ? "This theme has one appearance only." : undefined}>
        <Row testID="theme-current" icon="palette" title={theme.document?.name ?? "Ferryx"} value={theme.scheme === "dark" ? "Dark" : "Light"} />
        <Row title="Use the Ferryx colors" onPress={theme.clearTheme} disabled={!theme.document} />
      </RowGroup>
      {error ? (
        <View style={styles.block}>
          <ErrorNote message={error} />
        </View>
      ) : null}
      <RowGroup title="Import a sample file">
        {sampleThemes.map(sample => (
          <Row key={sample.name} testID={`import-${sample.name}`} title={sample.name} onPress={() => load(sample.source)} />
        ))}
      </RowGroup>
      <View style={styles.cards}>
        <TextField label="Theme file" help="t3code and VS Code theme files work." code multiline autoCapitalize="none" autoCorrect={false} value={source} onChangeText={setSource} />
        <Block>
          <Button kind="primary" label="Import" disabled={!source.trim()} onPress={() => load(source)} />
        </Block>
      </View>
      <Block title="License">
        <Text variant="caption" color="textSecondary" selectable>
          {T3CODE_NOTICE}
        </Text>
      </Block>
    </>
  );
}

type Page = { title: string; icon: IconName; Content: ComponentType; scrolls?: boolean };

export const pages = {
  type: { title: "Text", icon: "document", Content: TypePage },
  colors: { title: "Colors and icons", icon: "palette", Content: ColorsPage },
  buttons: { title: "Buttons", icon: "add", Content: ButtonsPage },
  rows: { title: "Rows", icon: "settings", Content: RowsPage },
  list: { title: "Long list", icon: "chat", Content: ListPage, scrolls: true },
  menus: { title: "Menus", icon: "more", Content: MenusPage },
  sheets: { title: "Sheets", icon: "expand", Content: SheetsPage },
  questions: { title: "Questions", icon: "question", Content: QuestionsPage },
  fields: { title: "Text fields", icon: "edit", Content: FieldsPage },
  feedback: { title: "Loading, errors and haptics", icon: "refresh", Content: FeedbackPage },
  theme: { title: "Theme files", icon: "palette", Content: ThemePage },
} satisfies Record<string, Page> as Record<PageName, Page>;
export type PageName =
  | "type"
  | "colors"
  | "buttons"
  | "rows"
  | "list"
  | "menus"
  | "sheets"
  | "questions"
  | "fields"
  | "feedback"
  | "theme";

const styles = StyleSheet.create({
  block: { marginBottom: space.xl },
  blockTitle: { paddingHorizontal: space.l, paddingBottom: space.s, fontWeight: "600" },
  blockContent: { paddingHorizontal: space.l, gap: space.m },
  cards: { gap: space.xl, marginBottom: space.xl },
  wrap: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.l },
  swatches: { flexDirection: "row", flexWrap: "wrap", gap: space.m },
  swatch: { minWidth: 96, gap: space.xs },
  color: { height: 44, borderRadius: 8, borderWidth: StyleSheet.hairlineWidth },
  preview: { minHeight: 120 },
});
