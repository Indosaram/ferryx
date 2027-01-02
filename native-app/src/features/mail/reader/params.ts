import type { NativeStackNavigationProp } from "@react-navigation/native-stack";

export type ReaderParams = {
  MailMessage: { emailId: string };
  MailAddress: { accountId: string; address: string; name?: string };
  MailLabels: { emailId: string; accountId: string };
  MailDelegate: { emailId: string; accountId: string };
  MailToolbar: undefined;
};

export type ReaderNavigation = NativeStackNavigationProp<ReaderParams>;
