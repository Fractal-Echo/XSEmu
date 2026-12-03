#include "AppSettings.h"
#include "CustomRunner.h"
#include "Paths.h"
#include "SaveTransfer.h"
#include "app/Services.h"
#include "shell/MainWindow.h"
#include "theme/Theme.h"
#include "widgets/ProgressBlock.h"

#include <QAbstractButton>
#include <QApplication>
#include <QComboBox>
#include <QDir>
#include <QFile>
#include <QJsonObject>
#include <QScrollArea>
#include <QTemporaryDir>
#include <QTest>

namespace {

// A made-up game in the library: its MicrosoftGame.config names an identity and a title id, which
// is what the Saves page finds the title's save folders by.
SaveTransfer::Title addGame(Services& s, const QString& root, const QString& identity, const QString& titleId)
{
    const QString folder = QDir(root).filePath(QStringLiteral("games/") + identity);
    QDir().mkpath(folder);
    QFile config(QDir(folder).filePath(QStringLiteral("MicrosoftGame.config")));
    if (config.open(QIODevice::WriteOnly))
        config.write(QStringLiteral("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Game configVersion=\"1\">\n"
                                    "  <Identity Name=\"%1\" Publisher=\"CN=Example\" Version=\"1.2.0.0\" />\n  <TitleId>%2</TitleId>\n"
                                    "  <ExecutableList><Executable Name=\"Fixture.exe\" Id=\"Game\" /></ExecutableList>\n"
                                    "  <ShellVisuals DefaultDisplayName=\"%1\" PublisherDisplayName=\"Contoso\" />\n</Game>\n")
                         .arg(identity, titleId)
                         .toUtf8());
    config.close();
    s.settings.setGameFolders({QDir(root).filePath(QStringLiteral("games"))});
    s.library.rescanNow();
    for (const Game& game : s.library.games()) {
        if (game.identityName == identity)
            return SaveTransfer::titleOf(game).value_or(SaveTransfer::Title{});
    }
    return {};
}

// A click is hit-tested where the widget sits on screen, so a button that exists but is not laid out
// yet (height 0), or one laid out below its list's fold, is never clicked: the press lands on the
// page, the signal does not fire, and what the test looks for next is never built. The page also
// rebuilds its rows after every job, so the button is looked up again on each poll instead of held.
// Waits until the named button is laid out, scrolls it into its list's view, and clicks it; false
// when it never got there.
bool clickInView(QWidget* root, const QString& name)
{
    const auto ready = [root, &name]() -> QAbstractButton* {
        auto* button = root->findChild<QAbstractButton*>(name);
        if (!button || !button->isVisibleTo(root) || button->height() <= 0)
            return nullptr;
        for (QWidget* parent = button->parentWidget(); parent; parent = parent->parentWidget()) {
            if (auto* area = qobject_cast<QScrollArea*>(parent)) {
                area->ensureWidgetVisible(button, 0, 0);
                if (!area->viewport()->rect().contains(QRect(button->mapTo(area->viewport(), QPoint()), button->size())))
                    return nullptr;
                break;
            }
        }
        return button;
    };
    if (!QTest::qWaitFor([&] { return ready() != nullptr; }, 5000))
        return false;
    QTest::mouseClick(ready(), Qt::LeftButton);
    return true;
}

}

class TestSavesPage : public QObject {
    Q_OBJECT
private slots:
    void savesPageTransfersAndRestoresASlot();
    void customRunnerIsASaveSourceAndTarget();
    void theSavesShownAreThoseOfThePickedGame();
};

void TestSavesPage::savesPageTransfersAndRestoresASlot()
{
    QTemporaryDir roots;
    QVERIFY(roots.isValid());
    qputenv("XSEMU_LAUNCHER_DATA", roots.filePath(QStringLiteral("app")).toUtf8());
    qputenv("XCL_DATA_ROOT", roots.filePath(QStringLiteral("core")).toUtf8());
    qputenv("XSEMU_RUNNERS_DIR", roots.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XCL_DXIL_CACHE", roots.filePath(QStringLiteral("dxil")).toUtf8());
    Theme::instance().install(*qApp);
    Services s;
    s.settings.setFirstLaunchDone(true);

    const QString slot = QStringLiteral("SARC0015");
    const auto time = QDateTime::currentDateTimeUtc();
    const Saves::Snapshot incoming{slot, QStringLiteral("Fixture slot"), time,
                                    {{QStringLiteral("Save Game Data"), "from Core"}}};
    const Saves::Snapshot previous{slot, QStringLiteral("Other fixture slot"), time,
                                    {{QStringLiteral("Save Game Data"), "old VIctory"}}};
    const SaveTransfer::Title title = addGame(s, roots.path(), QStringLiteral("ContosoStudios.SaveFixture"), QStringLiteral("1A2B3C4D"));
    QCOMPARE(title.id, QStringLiteral("1A2B3C4D"));
    SaveTransfer::Target core;
    SaveTransfer::Target victory;
    for (const auto& target : SaveTransfer::targets(title, s.settings, s.runners.specs())) {
        if (target.runner == QLatin1String("victory-nvidia"))
            victory = target;
    }
    // the legacy Core 0.3.0 ran: the launcher no longer runs it, but its saves stay a source
    QVERIFY(SaveTransfer::retiredTargets(title, s.settings, s.runners.specs()).isEmpty());
    core = SaveTransfer::Target{QStringLiteral("xsemu"),
                                QDir(roots.filePath(QStringLiteral("core"))).filePath(QStringLiteral("ContosoStudios.SaveFixture/gamesave/00000000-0000-0000-0000-00001a2b3c4d")),
                                SaveStore::Format::Core};
    QVERIFY(victory.format);
    QString error;
    QVERIFY2(SaveStore::write(core.root, *core.format, incoming, &error), qPrintable(error));
    const auto retired = SaveTransfer::retiredTargets(title, s.settings, s.runners.specs());
    QCOMPARE(retired.size(), 1);
    QCOMPARE(retired.first().runner, QStringLiteral("xsemu"));
    QCOMPARE(QDir::cleanPath(retired.first().root), QDir::cleanPath(core.root));
    QVERIFY2(SaveStore::write(victory.root, *victory.format, previous, &error), qPrintable(error));
    MainWindow w(s);
    w.resize(1280, 720);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Saves);
    QVERIFY2(clickInView(&w, QStringLiteral("transferSave-xsemu-") + slot), "the Core's slot has a Transfer button to click");
    auto* destination = w.findChild<QComboBox*>(QStringLiteral("saveDestination"));
    auto* proceed = w.findChild<QAbstractButton*>(QStringLiteral("continueSaveOperation"));
    QVERIFY(destination && proceed);
    const int targetIndex = destination->findData(victory.runner);
    QVERIFY(targetIndex >= 0);
    destination->setCurrentIndex(targetIndex);
    QVERIFY2(clickInView(&w, QStringLiteral("continueSaveOperation")), "the transfer dialog's Continue can be clicked");
    const auto* progress = w.findChild<ProgressBlock*>(QStringLiteral("saveOperation"));
    QVERIFY(progress);
    QTRY_COMPARE(progress->state(), ProgressBlock::State::Finished);
    const auto copied = SaveStore::read(victory.root, *victory.format, slot, &error);
    QVERIFY2(copied, qPrintable(error));
    QCOMPARE(copied->blobs, incoming.blobs);

    QVERIFY2(clickInView(&w, QStringLiteral("restoreSave-victory-nvidia")), "the backup the transfer made has a Restore button to click");
    QCOMPARE(progress->state(), ProgressBlock::State::Running);
    QTRY_COMPARE(progress->state(), ProgressBlock::State::Finished);
    const auto restored = SaveStore::read(victory.root, *victory.format, slot, &error);
    QVERIFY2(restored, qPrintable(error));
    QCOMPARE(restored->blobs, previous.blobs);
}

// A runner the user added is a save location like the curated ones: it has its own card on Saves,
// its slots transfer out, and the transfer dialog offers it as a destination.
void TestSavesPage::customRunnerIsASaveSourceAndTarget()
{
    QTemporaryDir roots;
    QVERIFY(roots.isValid());
    qputenv("XSEMU_LAUNCHER_DATA", roots.filePath(QStringLiteral("app")).toUtf8());
    qputenv("XCL_DATA_ROOT", roots.filePath(QStringLiteral("core")).toUtf8());
    qputenv("XSEMU_RUNNERS_DIR", roots.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XCL_DXIL_CACHE", roots.filePath(QStringLiteral("dxil")).toUtf8());
    Theme::instance().install(*qApp);

    const QJsonObject source{{QStringLiteral("commit"), QString(40, QLatin1Char('a'))},
                             {QStringLiteral("tree"), QString(40, QLatin1Char('b'))},
                             {QStringLiteral("needsTables"), false},
                             {QStringLiteral("precache"), QStringLiteral("warm")}};
    const auto custom = CustomRunner::victory(QStringLiteral("fixture/victory"), source);
    QVERIFY(custom);
    {
        AppSettings seed(Paths::settingsFile());
        seed.setCustomRunner(custom->repo, source.toVariantMap());
    }
    Services s;
    s.settings.setFirstLaunchDone(true);

    const QString slot = QStringLiteral("SARC0015");
    const Saves::Snapshot incoming{slot, QStringLiteral("Custom runner slot"), QDateTime::currentDateTimeUtc(),
                                   {{QStringLiteral("Save Game Data"), "from the fork"}}};
    const SaveTransfer::Title title = addGame(s, roots.path(), QStringLiteral("ContosoStudios.SaveFixture"), QStringLiteral("1A2B3C4D"));
    SaveTransfer::Target target;
    for (const auto& candidate : SaveTransfer::targets(title, s.settings, s.runners.specs())) {
        if (candidate.runner == custom->id)
            target = candidate;
    }
    QVERIFY2(target.format, "the custom runner has a save format");
    QString error;
    QVERIFY2(SaveStore::write(target.root, *target.format, incoming, &error), qPrintable(error));

    MainWindow w(s);
    w.resize(1280, 720);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Saves);
    QTRY_VERIFY(w.findChild<QWidget*>(QStringLiteral("saveRunner-") + custom->id));
    QVERIFY2(clickInView(&w, QStringLiteral("transferSave-") + custom->id + QLatin1Char('-') + slot), "the custom runner's slot is a transfer source");
    auto* destination = w.findChild<QComboBox*>(QStringLiteral("saveDestination"));
    QVERIFY(destination);
    QVERIFY2(destination->findData(custom->id) < 0, "a slot is not offered to its own runner");
    QVERIFY2(destination->findData(QStringLiteral("darner")) >= 0, "a curated runner is a destination");
    QVERIFY2(destination->findData(QStringLiteral("xsemu")) < 0, "a removed Core is never a destination");
}

// Without a game whose config names its title id there is nowhere to look; with two, the page shows
// the saves of the one picked, each title in its own save folders.
void TestSavesPage::theSavesShownAreThoseOfThePickedGame()
{
    QTemporaryDir roots;
    QVERIFY(roots.isValid());
    qputenv("XSEMU_LAUNCHER_DATA", roots.filePath(QStringLiteral("app")).toUtf8());
    qputenv("XCL_DATA_ROOT", roots.filePath(QStringLiteral("core")).toUtf8());
    qputenv("XSEMU_RUNNERS_DIR", roots.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XCL_DXIL_CACHE", roots.filePath(QStringLiteral("dxil")).toUtf8());
    Theme::instance().install(*qApp);
    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 720);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Saves);
    QTRY_VERIFY(w.findChild<QWidget*>(QStringLiteral("savesNoGame")));
    auto* import = w.findChild<QWidget*>(QStringLiteral("importSaves"));
    auto* picker = w.findChild<QComboBox*>(QStringLiteral("savesGame"));
    QVERIFY(import && picker);
    QVERIFY(!import->isEnabled());
    QVERIFY(!picker->isVisible());

    const SaveTransfer::Title first = addGame(s, roots.path(), QStringLiteral("ContosoStudios.SaveFixture"), QStringLiteral("1A2B3C4D"));
    const SaveTransfer::Title second = addGame(s, roots.path(), QStringLiteral("FabrikamGames.OtherFixture"), QStringLiteral("0BADF00D"));
    QCOMPARE(second.scid(), QStringLiteral("00000000-0000-0000-0000-00000badf00d"));
    SaveTransfer::Target victory;
    for (const auto& target : SaveTransfer::targets(second, s.settings, s.runners.specs())) {
        if (target.runner == QLatin1String("victory-nvidia"))
            victory = target;
    }
    QVERIFY(victory.format);
    QVERIFY(victory.root.contains(QStringLiteral("/0BADF00D/")));
    QString error;
    QVERIFY2(SaveStore::write(victory.root, *victory.format,
                              {QStringLiteral("SARC0042"), QStringLiteral("Other title"), QDateTime::currentDateTimeUtc(), {{QStringLiteral("Save Game Data"), "b"}}},
                              &error),
             qPrintable(error));
    QTRY_VERIFY(picker->isVisible());
    QCOMPARE(picker->count(), 2);
    QVERIFY(import->isEnabled());
    const QString slot = QStringLiteral("transferSave-victory-nvidia-SARC0042");
    picker->setCurrentIndex(picker->findData(second.package));
    QTRY_VERIFY(w.findChild<QWidget*>(slot));
    picker->setCurrentIndex(picker->findData(first.package));
    QTRY_VERIFY(!w.findChild<QWidget*>(slot));
    QTRY_VERIFY(w.findChild<QWidget*>(QStringLiteral("saveRunner-victory-nvidia")));
}

QTEST_MAIN(TestSavesPage)
#include "tst_savespage.moc"
