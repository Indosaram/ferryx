import type { ComponentType } from "react";

import { strings } from "../../../strings";
import { Loading } from "../../../ui";
import { useMailStoreNow } from "../data";

/** A screen that needs an open mail store waits here while the chosen computer is being reached. */
export const opened = <Props extends object>(Body: ComponentType<Props>) =>
  function Opened(props: Props) {
    return useMailStoreNow() ? <Body {...props} /> : <Loading label={strings.mail.preparing} />;
  };
