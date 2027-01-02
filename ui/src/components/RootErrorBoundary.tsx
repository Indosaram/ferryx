import { Component, type ErrorInfo, type ReactNode } from "react";
import { BUILD_STAMP } from "../lib/buildStamp";
import { bootTrace } from "../lib/tauri";

export interface RootErrorBoundaryProps {
  children: ReactNode;
  onReload?: () => void;
}

interface RootErrorBoundaryState {
  error: Error | null;
}

export class RootErrorBoundary extends Component<RootErrorBoundaryProps, RootErrorBoundaryState> {
  state: RootErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: Error): RootErrorBoundaryState {
    return { error };
  }

  componentDidCatch(error: Error, errorInfo: ErrorInfo): void {
    console.error("Ferryx UI crashed", error, errorInfo.componentStack);
    void bootTrace("react.error", {
      name: error.name,
      message: error.message.slice(0, 200),
    });
  }

  private handleReload = (): void => {
    if (this.props.onReload) {
      this.props.onReload();
      return;
    }
    window.location.reload();
  };

  render(): ReactNode {
    const { error } = this.state;
    if (!error) return this.props.children;
    return (
      <main
        role="alert"
        style={{
          minHeight: "100dvh",
          display: "flex",
          flexDirection: "column",
          alignItems: "center",
          justifyContent: "center",
          gap: "1rem",
          padding: "max(env(safe-area-inset-top), 1.5rem) 1.5rem max(env(safe-area-inset-bottom), 1.5rem)",
          font: "1rem/1.5 system-ui, sans-serif",
          textAlign: "center",
        }}
      >
        <p style={{ margin: 0 }}>Ferryx hit an unexpected UI error. Reload to recover.</p>
        {error.message ? (
          <code
            style={{
              maxWidth: "36rem",
              fontSize: "0.8125rem",
              opacity: 0.8,
              wordBreak: "break-word",
            }}
          >
            {error.message}
          </code>
        ) : null}
        <button
          type="button"
          onClick={this.handleReload}
          style={{
            minHeight: "2.75rem",
            padding: "0 1.25rem",
            borderRadius: "0.5rem",
            border: "1px solid currentColor",
            background: "transparent",
            color: "inherit",
            font: "inherit",
            cursor: "pointer",
          }}
        >
          Reload
        </button>
        <p style={{ margin: 0, fontSize: "0.75rem", opacity: 0.7 }}>Build {BUILD_STAMP}</p>
      </main>
    );
  }
}
