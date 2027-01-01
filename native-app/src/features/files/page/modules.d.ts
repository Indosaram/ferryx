declare module "pdf-files" {
  const files: Readonly<Record<string, string>>;
  export default files;
}
declare module "pdfjs-dist/legacy/build/pdf.mjs" {
  export * from "pdfjs-dist";
}
declare module "pdf-worker" {
  const source: string;
  export default source;
}
declare module "*.css" {}
