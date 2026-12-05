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

// A made-up title: the identity and title id its MicrosoftGame.config would name.
const SaveTransfer::Title kTitle{QStringLiteral("ContosoStudios.SaveFixture"), QStringLiteral("1A2B3C4D"), QStringLiteral("Save Fixture")};

Saves::Snapshot slot(const QByteArray& bytes)
{
    return {QStringLiteral("SARC0015"), QStringLiteral("Fixture slot"), QDateTime::currentDateTimeUtc(),
            {{QStringLiteral("Save Game Data"), bytes}, {QStringLiteral("Save Game Header"), "fixture header"}}};
}

}

class TestSaveTransfer : public QObject {
    Q_OBJECT
private slots:
    // The title comes from a library game's MicrosoftGame.config: its identity names the Core's data
    // folder, its <TitleId> the runners' data folder and, by the usual convention, the SCID.
    void aGamesConfigNamesItsTitle()
    {
        Game game;
        game.folder = QStringLiteral("/games/Save Fixture");
        game.identityName = QStringLiteral("ContosoStudios.SaveFixture");
        game.displayName = QStringLiteral("Save Fixture");
        game.xboxTitleId = QStringLiteral("1a2b3c4d");
        const auto title = SaveTransfer::titleOf(game);
        QVERIFY(title);
        QCOMPARE(title->package, QStringLiteral("ContosoStudios.SaveFixture"));
        QCOMPARE(title->id, QStringLiteral("1A2B3C4D"));
        QCOMPARE(title->name, QStringLiteral("Save Fixture"));
        QCOMPARE(title->scid(), QStringLiteral("00000000-0000-0000-0000-00001a2b3c4d"));
        game.xboxTitleId = QStringLiteral("0x00ABC12");
        QCOMPARE(SaveTransfer::titleOf(game)->id, QStringLiteral("000ABC12"));
        for (const QString& bad : {QString(), QStringLiteral("XYZ"), QStringLiteral("123456789"), QStringLiteral("0x")}) {
            game.xboxTitleId = bad;
            QVERIFY2(!SaveTransfer::titleOf(game), qPrintable(bad));
        }
        game.xboxTitleId = QStringLiteral("1A2B3C4D");
        game.identityName.clear();
        QVERIFY(!SaveTransfer::titleOf(game));

        // two copies of a title are one title; a game without a title id is none
        Game copy = game;
        copy.identityName = QStringLiteral("ContosoStudios.SaveFixture");
        copy.folder = QStringLiteral("/games/Save Fixture (copy)");
        Game second = copy;
        second.identityName = QStringLiteral("NorthwindInteractive.SignalGarden");
        second.xboxTitleId = QStringLiteral("5A6D0C41");
        const auto titles = SaveTransfer::titles({game, copy, copy, second});
        QCOMPARE(titles.size(), 2);
        QCOMPARE(titles.at(0).package, QStringLiteral("ContosoStudios.SaveFixture"));
        QCOMPARE(titles.at(1).id, QStringLiteral("5A6D0C41"));
    }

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
        const auto targets = SaveTransfer::targets(kTitle, settings, curated);
        qsizetype usable = 0;
        for (const auto& target : targets) {
            if (target.runner == QLatin1String("xsemu")) {
                QCOMPARE(target.format, SaveStore::Format::Core);
                QVERIFY(target.root.startsWith(temp.filePath(QStringLiteral("core/"))));
            } else if (target.runner == QLatin1String("xvalkyrie") || target.runner == QLatin1String("openscarlett")
                       || target.runner == QLatin1String("larp")) {
                QVERIFY(!target.format);
            } else {
                QCOMPARE(target.format, SaveStore::Format::Victory);
                QVERIFY(target.root.startsWith(QDir(Paths::runnerDir(target.runner)).filePath(QStringLiteral("data/1A2B3C4D/saves/"))));
            }
            if (target.format)
                ++usable;
        }
        // every runner but three (XValkyrie, OpenScarlett, larp) has a VIctory-lineage profile (VIctory-SandBar among them); Darner names its
        // profile DARNER_DATA_DIR
        QCOMPARE(usable, 13);
        QCOMPARE(targets.size(), 16);
        QVERIFY(!QDir(temp.filePath(QStringLiteral("runners"))).exists());

        // the Cores 0.3.0 shipped are sources only, and only where their save folders exist
        QVERIFY(SaveTransfer::retiredTargets(kTitle, settings, curated).isEmpty());
        const QString scid = QStringLiteral("00000000-0000-0000-0000-00001a2b3c4d");
        const QString legacy = temp.filePath(QStringLiteral("core/ContosoStudios.SaveFixture/gamesave/") + scid);
        const QString bundled = QDir(Paths::runnerDir(QStringLiteral("xsemu-core"))).filePath(QStringLiteral("data/1A2B3C4D/saves/0009000000000001/") + scid);
        QVERIFY(QDir().mkpath(legacy));
        QVERIFY(QDir().mkpath(bundled));
        const auto retired = SaveTransfer::retiredTargets(kTitle, settings, curated);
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
        const auto targets = SaveTransfer::targets(kTitle, settings, runners.specs());
        const SaveTransfer::Target* target = nullptr;
        for (const auto& candidate : targets) {
            if (candidate.runner == custom->id)
                target = &candidate;
        }
        QVERIFY2(target, "the custom runner is in the transfer list");
        QCOMPARE(target->format, SaveStore::Format::Victory);
        QCOMPARE(QDir::cleanPath(target->root),
                 QDir::cleanPath(QDir(Paths::runnerDir(custom->id)).filePath(QStringLiteral("data/1A2B3C4D/saves/0009000000000001/00000000-0000-0000-0000-00001a2b3c4d"))));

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
        const auto targets = SaveTransfer::targets(kTitle, settings, curated);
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
