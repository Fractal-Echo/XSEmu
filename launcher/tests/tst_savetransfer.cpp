#include "AppSettings.h"
#include "CustomRunner.h"
#include "Runner.h"
#include "RunnerManager.h"
#include "Paths.h"
#include "SaveArchive.h"
#include "SaveTransfer.h"

#include <QDir>
#include <QFile>
#include <QTemporaryDir>
#include <QTest>

namespace {

Saves::Snapshot slot(const QByteArray& bytes)
{
    return {QStringLiteral("SARC0015"), QStringLiteral("Fixture slot"), QDateTime::currentDateTimeUtc(),
            {{QStringLiteral("Save Game Data"), bytes}, {QStringLiteral("Save Game Header"), "fixture header"}}};
}

}

class TestSaveTransfer : public QObject {
    Q_OBJECT
private slots:
    void usesLauncherSavePaths()
    {
        QTemporaryDir temp;
        QVERIFY(temp.isValid());
        qputenv("XSEMU_LAUNCHER_DATA", temp.filePath(QStringLiteral("launcher")).toUtf8());
        qputenv("XSEMU_RUNNERS_DIR", temp.filePath(QStringLiteral("runners")).toUtf8());
        qputenv("XCL_DATA_ROOT", temp.filePath(QStringLiteral("core")).toUtf8());
        AppSettings settings;
        QList<const RunnerSpec*> curated;
        for (const RunnerSpec& spec : Runners::curated())
            curated << &spec;
        const auto targets = SaveTransfer::targets(settings, curated);
        qsizetype usable = 0;
        for (const auto& target : targets) {
            if (target.runner == QLatin1String("xsemu")) {
                QCOMPARE(target.format, SaveStore::Format::Core);
                QVERIFY(target.root.startsWith(temp.filePath(QStringLiteral("core/"))));
            } else if (target.runner == QLatin1String("xvalkyrie") || target.runner == QLatin1String("openscarlett")) {
                QVERIFY(!target.format);
            } else {
                QCOMPARE(target.format, SaveStore::Format::Victory);
                QVERIFY(target.root.startsWith(QDir(Paths::runnerDir(target.runner)).filePath(QStringLiteral("data/7952987A/saves/"))));
            }
            if (target.format)
                ++usable;
        }
        // every runner but two has a VIctory-lineage profile (VIctory-SandBar among them); Darner names its
        // profile DARNER_DATA_DIR
        QCOMPARE(usable, 13);
        QCOMPARE(targets.size(), 15);
        QVERIFY(!QDir(temp.filePath(QStringLiteral("runners"))).exists());

        // the Cores 0.3.0 shipped are sources only, and only where their save folders exist
        QVERIFY(SaveTransfer::retiredTargets(settings, curated).isEmpty());
        const QString scid = QStringLiteral("00000000-0000-0000-0000-00007952987a");
        const QString legacy = temp.filePath(QStringLiteral("core/") + SaveTransfer::titleId() + QStringLiteral("/gamesave/") + scid);
        const QString bundled = QDir(Paths::runnerDir(QStringLiteral("xsemu-core"))).filePath(QStringLiteral("data/7952987A/saves/0009000000000001/") + scid);
        QVERIFY(QDir().mkpath(legacy));
        QVERIFY(QDir().mkpath(bundled));
        const auto retired = SaveTransfer::retiredTargets(settings, curated);
        QCOMPARE(retired.size(), 2);
        QCOMPARE(retired.at(0).runner, QStringLiteral("xsemu-core"));
        QCOMPARE(retired.at(0).format, SaveStore::Format::Victory);
        QCOMPARE(QDir::cleanPath(retired.at(0).root), QDir::cleanPath(bundled));
        QCOMPARE(retired.at(1).runner, QStringLiteral("xsemu"));
        QCOMPARE(retired.at(1).format, SaveStore::Format::Core);
        QCOMPARE(QDir::cleanPath(retired.at(1).root), QDir::cleanPath(legacy));
        QCOMPARE(SaveTransfer::retiredName(QStringLiteral("xsemu-core")), QStringLiteral("XSEmu Core (removed)"));
        QVERIFY(SaveTransfer::retiredName(QStringLiteral("darner")).isEmpty());
    }

    // A custom runner is a VIctory-lineage fork, so its profile is a save location like the curated
    // ones: it must appear as a transfer source and destination, not be missing from the list.
    void customRunnerIsATransferTarget()
    {
        QTemporaryDir temp;
        QVERIFY(temp.isValid());
        qputenv("XSEMU_LAUNCHER_DATA", temp.filePath(QStringLiteral("launcher")).toUtf8());
        qputenv("XSEMU_RUNNERS_DIR", temp.filePath(QStringLiteral("runners")).toUtf8());
        qputenv("XCL_DATA_ROOT", temp.filePath(QStringLiteral("core")).toUtf8());
        AppSettings settings(temp.filePath(QStringLiteral("settings.ini")));
        const QJsonObject source{{QStringLiteral("commit"), QString(40, QLatin1Char('a'))},
                                 {QStringLiteral("tree"), QString(40, QLatin1Char('b'))},
                                 {QStringLiteral("needsTables"), false},
                                 {QStringLiteral("precache"), QStringLiteral("warm")}};
        const auto custom = CustomRunner::victory(QStringLiteral("fixture/victory"), source);
        QVERIFY(custom);
        settings.setCustomRunner(custom->repo, source.toVariantMap());
        RunnerManager runners;
        runners.setSettings(&settings);
        const auto targets = SaveTransfer::targets(settings, runners.specs());
        const SaveTransfer::Target* target = nullptr;
        for (const auto& candidate : targets) {
            if (candidate.runner == custom->id)
                target = &candidate;
        }
        QVERIFY2(target, "the custom runner is in the transfer list");
        QCOMPARE(target->format, SaveStore::Format::Victory);
        QCOMPARE(QDir::cleanPath(target->root),
                 QDir::cleanPath(QDir(Paths::runnerDir(custom->id)).filePath(QStringLiteral("data/7952987A/saves/0009000000000001/00000000-0000-0000-0000-00007952987a"))));

        // and a slot transfers into it with the same backup rule as a built-in runner
        const auto incoming = slot("custom runner data");
        const QString data = temp.filePath(QStringLiteral("app"));
        QString error;
        QVERIFY2(SaveStore::write(target->root, *target->format, slot("old custom data"), &error), qPrintable(error));
        QVERIFY2(SaveTransfer::install(*target, incoming, data, {}, &error), qPrintable(error));
        const auto written = SaveStore::read(target->root, *target->format, incoming.name, &error);
        QVERIFY2(written, qPrintable(error));
        QCOMPARE(written->blobs, incoming.blobs);
        QCOMPARE(SaveTransfer::backups(*target, data).size(), 1);
    }

    // Only a runner's own declared profile counts: a VICTORY_DATA_DIR in the launcher's environment
    // (a standalone VIctory install on the same PC) must not turn a runner into a save destination.
    void inheritedEnvironmentIsNotASaveLayout()
    {
        QTemporaryDir temp;
        QVERIFY(temp.isValid());
        qputenv("XSEMU_LAUNCHER_DATA", temp.filePath(QStringLiteral("launcher")).toUtf8());
        qputenv("XSEMU_RUNNERS_DIR", temp.filePath(QStringLiteral("runners")).toUtf8());
        qputenv("XCL_DATA_ROOT", temp.filePath(QStringLiteral("core")).toUtf8());
        qputenv("VICTORY_DATA_DIR", temp.filePath(QStringLiteral("elsewhere/VIctory")).toUtf8());
        AppSettings settings;
        QList<const RunnerSpec*> curated;
        for (const RunnerSpec& spec : Runners::curated())
            curated << &spec;
        const auto targets = SaveTransfer::targets(settings, curated);
        qunsetenv("VICTORY_DATA_DIR");
        for (const auto& target : targets) {
            if (target.runner == QLatin1String("xvalkyrie") || target.runner == QLatin1String("openscarlett")) {
                QVERIFY2(!target.format, qPrintable(target.runner));
                QVERIFY2(target.root.isEmpty(), qPrintable(target.root));
            }
        }
    }

    void backsUpOverwrittenSlotsAndRestoresBothDirections()
    {
        QTemporaryDir temp;
        QVERIFY(temp.isValid());
        const SaveTransfer::Target core{QStringLiteral("xsemu"), temp.filePath(QStringLiteral("core")), SaveStore::Format::Core};
        const SaveTransfer::Target victory{QStringLiteral("victory-nvidia"), temp.filePath(QStringLiteral("victory")), SaveStore::Format::Victory};
        const QString data = temp.filePath(QStringLiteral("app"));
        const auto original = slot("old Core data");
        const auto incoming = slot("new VIctory data");
        QString error;
        QVERIFY2(SaveStore::write(core.root, *core.format, original, &error), qPrintable(error));
        QVERIFY2(SaveStore::write(victory.root, *victory.format, incoming, &error), qPrintable(error));
        const auto fromVictory = SaveStore::read(victory.root, *victory.format, incoming.name, &error);
        QVERIFY2(fromVictory, qPrintable(error));
        QVERIFY2(SaveTransfer::install(core, *fromVictory, data, {}, &error), qPrintable(error));
        const auto overwritten = SaveStore::read(core.root, *core.format, incoming.name, &error);
        QVERIFY2(overwritten, qPrintable(error));
        QCOMPARE(overwritten->blobs, incoming.blobs);
        const auto backups = SaveTransfer::backups(core, data);
        QCOMPARE(backups.size(), 1);
        QCOMPARE(backups.front().slot, original.name);
        QVERIFY(!SaveTransfer::restore(victory, backups.front(), data, {}, &error));
        QVERIFY2(SaveTransfer::restore(core, backups.front(), data, {}, &error), qPrintable(error));
        QCOMPARE(SaveTransfer::backups(core, data).size(), 2);
        const auto restored = SaveStore::read(core.root, *core.format, original.name, &error);
        QVERIFY2(restored, qPrintable(error));
        QCOMPARE(restored->blobs, original.blobs);
        QVERIFY2(SaveTransfer::install(victory, *restored, data, {}, &error), qPrintable(error));
        const auto copied = SaveStore::read(victory.root, *victory.format, original.name, &error);
        QVERIFY2(copied, qPrintable(error));
        QCOMPARE(copied->blobs, original.blobs);
    }

    void leavesExistingSlotUntouchedIfBackupCannotBeWritten()
    {
        QTemporaryDir temp;
        QVERIFY(temp.isValid());
        const SaveTransfer::Target target{QStringLiteral("xsemu"), temp.filePath(QStringLiteral("core")), SaveStore::Format::Core};
        const auto original = slot("original");
        QString error;
        QVERIFY2(SaveStore::write(target.root, *target.format, original, &error), qPrintable(error));
        QFile notADirectory(temp.filePath(QStringLiteral("launcher")));
        QVERIFY(notADirectory.open(QIODevice::WriteOnly));
        notADirectory.close();
        QVERIFY(!SaveTransfer::install(target, slot("overwrite"), notADirectory.fileName(), {}, &error));
        QVERIFY(error.contains(QStringLiteral("backup")));
        const auto existing = SaveStore::read(target.root, *target.format, original.name, &error);
        QVERIFY2(existing, qPrintable(error));
        QCOMPARE(existing->blobs, original.blobs);
    }
};

QTEST_GUILESS_MAIN(TestSaveTransfer)
#include "tst_savetransfer.moc"
