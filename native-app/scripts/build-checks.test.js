import { describe, expect, test } from "bun:test";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { checkRegistrars } = require("../modules/ferryx-core/buildChecks.js");

const VALID_MAPPING = [
  "com.google.mlkit.vision.barcode.internal.BarcodeRegistrar -> com.google.mlkit.vision.barcode.internal.BarcodeRegistrar:",
  "    1:1:void <init>() -> <init>",
  "com.google.firebase.messaging.FirebaseMessagingRegistrar -> com.google.firebase.messaging.FirebaseMessagingRegistrar:",
  "    1:1:void <init>() -> <init>",
  "com.google.firebase.components.ComponentRegistrar -> com.google.firebase.components.ComponentRegistrar:",
  "    java.util.List getComponents() -> getComponents",
  "androidx.work.impl.WorkDatabase_Impl -> androidx.work.impl.WorkDatabase_Impl:",
  "    1:1:void <init>() -> <init>",
  "androidx.work.impl.WorkDatabase_Impl$1 -> androidx.work.impl.WorkDatabase_Impl$1:",
  "    1:1:void <init>(androidx.work.impl.WorkDatabase_Impl,int) -> <init>",
  "androidx.work.impl.model.WorkSpecDao_Impl -> androidx.work.impl.model.WorkSpecDao_Impl:",
  "    1:1:void <init>(androidx.room.RoomDatabase) -> <init>",
  "androidx.work.WorkManagerInitializer -> androidx.work.WorkManagerInitializer:",
  "    1:1:void <init>() -> <init>",
  "androidx.startup.Initializer -> androidx.startup.Initializer:",
  "    java.lang.Object create(android.content.Context) -> create",
  "androidx.startup.AppInitializer -> androidx.startup.AppInitializer:",
  "    1:1:void <init>(android.content.Context) -> <init>",
  "androidx.lifecycle.viewmodel.ViewModelInitializer -> androidx.lifecycle.viewmodel.ViewModelInitializer:",
  "    1:1:void <init>(java.lang.Class,kotlin.jvm.functions.Function1) -> <init>",
  "androidx.work.impl.workers.ConstraintTrackingWorker -> androidx.work.impl.workers.ConstraintTrackingWorker:",
  "    1:1:void <init>(android.content.Context,androidx.work.WorkerParameters) -> <init>",
  "com.ferryx.mail.MailSyncWorker -> com.ferryx.mail.MailSyncWorker:",
  "    1:1:void <init>(android.content.Context,androidx.work.WorkerParameters) -> <init>",
].join("\n");

describe("checkRegistrars", () => {
  test("passes when all reflection-instantiated classes keep their required constructors", () => {
    expect(() => checkRegistrars(VALID_MAPPING)).not.toThrow();
  });

  test("fails when a Room *_Impl database loses its no-arg constructor", () => {
    const broken = VALID_MAPPING.replace(
      "androidx.work.impl.WorkDatabase_Impl -> androidx.work.impl.WorkDatabase_Impl:\n    1:1:void <init>() -> <init>",
      "androidx.work.impl.WorkDatabase_Impl -> androidx.work.impl.WorkDatabase_Impl:\n    1:1:void clearAllTables() -> clearAllTables",
    );
    expect(() => checkRegistrars(broken)).toThrow(/WorkDatabase_Impl lost its constructor/);
  });

  test("fails when a startup Initializer loses its no-arg constructor", () => {
    const broken = VALID_MAPPING.replace(
      "androidx.work.WorkManagerInitializer -> androidx.work.WorkManagerInitializer:\n    1:1:void <init>() -> <init>",
      "androidx.work.WorkManagerInitializer -> androidx.work.WorkManagerInitializer:\n    1:1:java.lang.Object create(android.content.Context) -> create",
    );
    expect(() => checkRegistrars(broken)).toThrow(/WorkManagerInitializer lost its constructor/);
  });

  test("fails when a WorkManager worker loses its (Context, WorkerParameters) constructor", () => {
    const broken = VALID_MAPPING.replace(
      "androidx.work.impl.workers.ConstraintTrackingWorker -> androidx.work.impl.workers.ConstraintTrackingWorker:\n    1:1:void <init>(android.content.Context,androidx.work.WorkerParameters) -> <init>",
      "androidx.work.impl.workers.ConstraintTrackingWorker -> androidx.work.impl.workers.ConstraintTrackingWorker:\n    1:1:com.google.common.util.concurrent.ListenableFuture startWork() -> startWork",
    );
    expect(() => checkRegistrars(broken)).toThrow(/ConstraintTrackingWorker lost its constructor/);
  });

  test("fails when a ComponentRegistrar loses its no-arg constructor", () => {
    const broken = VALID_MAPPING.replace(
      "com.google.firebase.messaging.FirebaseMessagingRegistrar -> com.google.firebase.messaging.FirebaseMessagingRegistrar:\n    1:1:void <init>() -> <init>",
      "com.google.firebase.messaging.FirebaseMessagingRegistrar -> com.google.firebase.messaging.FirebaseMessagingRegistrar:\n    1:1:java.util.List getComponents() -> getComponents",
    );
    expect(() => checkRegistrars(broken)).toThrow(/FirebaseMessagingRegistrar lost its constructor/);
  });

  test("fails on an empty mapping", () => {
    expect(() => checkRegistrars("")).toThrow(/no registrar/);
  });
});
