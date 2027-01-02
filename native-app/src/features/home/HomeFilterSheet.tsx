import type { NativeStackScreenProps } from "@react-navigation/native-stack";

import { strings } from "../../strings";
import { Button, Row, RowGroup, Screen, Sheet } from "../../ui";
import { statusOf } from "../machines/describe";
import { useFleetState } from "../worktrees/WorktreesProvider";
import type { HomeParams } from "./screens";
import { useHomeView } from "./useHomeView";
import { isFiltered, ORDERS, SHOWN } from "./view";

/** Which worktrees are listed, and in which order. Every choice shows at once behind the sheet. */
export function HomeFilterSheet({ navigation }: NativeStackScreenProps<HomeParams, "HomeFilter">) {
  const { sections } = useFleetState();
  const [view, setView] = useHomeView();
  const say = strings.home;
  return (
    <Sheet title={say.filter} onClose={navigation.goBack} scrolls>
      <Screen>
        <RowGroup title={say.showTitle}>
          {SHOWN.map((show) => <Row key={show} testID={`show:${show}`} title={say.show[show]} selected={view.show === show} onPress={() => setView({ show })} />)}
        </RowGroup>
        <RowGroup title={say.orderTitle}>
          {ORDERS.map((order) => <Row key={order} testID={`order:${order}`} title={say.order[order]} selected={view.order === order} onPress={() => setView({ order })} />)}
        </RowGroup>
        {sections.length > 1 ? (
          <RowGroup title={say.computers}>
            {[
              <Row key="all" testID="computer:all" title={say.allComputers} selected={view.computer === null} onPress={() => setView({ computer: null })} />,
              ...sections.map(({ key, name, machine }) => <Row key={key} testID={`computer:${name}`} title={name} status={statusOf(machine)} selected={view.computer === key} onPress={() => setView({ computer: key })} />),
            ]}
          </RowGroup>
        ) : null}
        {isFiltered(view) ? <Button testID="clear-filters" label={say.clear} wide onPress={() => setView({ computer: null, show: "current" })} /> : null}
      </Screen>
    </Sheet>
  );
}
