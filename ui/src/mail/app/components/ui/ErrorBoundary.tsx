import { Component, createRef, type ErrorInfo, type ReactNode } from "react";
import i18next from "i18next";
import { errorDetail } from "../../../../lib/userFacingError";
import { tr } from "../../i18n/language";

export interface ErrorBoundaryProps {
  children: ReactNode;
}

export interface ErrorBoundaryState {
  hasError: boolean;
  error: Error | null;
}

export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  private reloadButtonRef = createRef<HTMLButtonElement>();

  constructor(props: ErrorBoundaryProps) {
    super(props);
    this.state = { hasError: false, error: null };
  }

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { hasError: true, error };
  }

  componentDidCatch(error: Error, errorInfo: ErrorInfo): void {
    console.error("ErrorBoundary caught an error:", error, errorInfo.componentStack);
  }

  componentDidUpdate(_: ErrorBoundaryProps, prevState: ErrorBoundaryState): void {
    if (!prevState.hasError && this.state.hasError) {
      this.reloadButtonRef.current?.focus();
    }
  }

  handleReload = (): void => {
    window.location.reload();
  };

  render(): ReactNode {
    if (this.state.hasError) {
      const detail = this.state.error ? errorDetail(this.state.error) : null;
      return (
        <main className="flex h-full items-center justify-center overflow-y-auto bg-background p-4">
          <div className="max-w-md w-full text-center" role="alert" aria-live="assertive" aria-labelledby="app-error-title">
            <div className="mb-6">
              <div className="w-16 h-16 mx-auto mb-4 rounded-full bg-destructive/10 flex items-center justify-center">
                <svg
                  className="w-8 h-8 text-destructive"
                  fill="none"
                  stroke="currentColor"
                  viewBox="0 0 24 24"
                  xmlns="http://www.w3.org/2000/svg"
                >
                  <path
                    strokeLinecap="round"
                    strokeLinejoin="round"
                    strokeWidth={2}
                    d="M12 9v2m0 4h.01m-6.938 4h13.856c1.54 0 2.502-1.667 1.732-3L13.732 4c-.77-1.333-2.694-1.333-3.464 0L3.34 16c-.77 1.333.192 3 1.732 3z"
                  />
                </svg>
              </div>
              <h1 id="app-error-title" className="text-xl font-semibold text-foreground mb-2">
                {i18next.t("errorBoundary.title")}
              </h1>
              <p className="text-sm text-muted-foreground mb-4">
                {i18next.t("errorBoundary.description")}
              </p>
              {detail && (
                <details className="mb-6 text-left">
                  <summary className="cursor-pointer select-none text-xs text-muted-foreground hover:text-foreground">
                    {tr("Details", "자세히")}
                  </summary>
                  <pre
                    data-testid="error-detail"
                    className="mt-1.5 max-h-40 overflow-auto rounded-md bg-muted border border-border p-3 font-mono text-xs text-destructive whitespace-pre-wrap break-all"
                  >
                    {detail}
                  </pre>
                </details>
              )}
            </div>
            <button
              ref={this.reloadButtonRef}
              onClick={this.handleReload}
              className="inline-flex items-center justify-center rounded-md text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50 bg-primary text-primary-foreground shadow hover:bg-primary/90 h-9 px-4 py-2"
            >
              {i18next.t("errorBoundary.reload")}
            </button>
          </div>
        </main>
      );
    }

    return this.props.children;
  }
}
