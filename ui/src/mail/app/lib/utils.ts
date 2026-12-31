import { clsx, type ClassValue } from "clsx";
import { twMerge } from "tailwind-merge";
import { mailErrorMessage } from "../mail_errors";

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs));
}

export function getErrorMessage(error: unknown, fallback: string): string {
  return mailErrorMessage(error, fallback);
}

