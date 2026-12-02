#pragma once

#include "core/EmulatorController.h"
#include "core/Game.h"

#include <QSpacerItem>
#include <QWidget>

class ArtworkCard;
class Badge;
class Button;
class DetailsHero;
class InfoCard;
class Label;
class ElidedLabel;
class QScrollArea;
class RunProfileEditor;
class RunsWithSelector;
class SegmentedControl;
class Services;
class Toggle;

// Game details (Game details page): the hero band with cover, title (or the game's logo) and play
// record; the action bar (Play / Warm up, shader state, Open folder, more); and six cards: the game's
// facts, the shader cache as far as the launcher can tell, the last run, its artwork (ArtworkCard),
// per-game overrides that write the title's own xcl.toml (or the launcher's per-game settings), the
// choices the game's third-party runner takes for this game only (RunnerSpec::settings), and the
// game's own run profile when it has one.
// Reached from a cover tile; Back returns.
class GameDetailsPage : public QWidget {
    Q_OBJECT
public:
    explicit GameDetailsPage(Services& services, QWidget* parent = nullptr);
    void setGame(const Game& game);
    RunsWithSelector* runsWith() const { return m_runsWith; }
    Game game() const { return m_game; }

signals:
    void back();
    void playRequested(const Game& game);
    void warmupRequested(const Game& game);
    void manageRunners();

protected:
    void resizeEvent(QResizeEvent* event) override;

private:
    void refresh();
    void refreshOverrides();
    void refreshRunnerSettings(const RunnerSpec* runner);
    void refreshRunProfile();
    void requestPlay();
    void onStats();
    void onExit(const EmulatorController::ExitInfo& info);

    Services& m_s;
    Game m_game;
    QScrollArea* m_scroll = nullptr;
    DetailsHero* m_hero;
    Button* m_primary;
    Button* m_secondary;
    Badge* m_state;
    RunsWithSelector* m_runsWith;
    Button* m_openFolder;
    Button* m_more;
    InfoCard* m_gameCard;
    InfoCard* m_cacheCard;
    InfoCard* m_runCard;
    ArtworkCard* m_artCard;
    InfoCard* m_overrides;
    Label* m_overridesNote;
    InfoCard* m_runnerCard;                  // the runner's own choices for this game; hidden when it has none
    QList<SegmentedControl*> m_runnerSegs;   // one per row, rebuilt when the game's runner changes
    QString m_runnerCardId;                  // the runner the rows were built for
    InfoCard* m_profileCard;
    Toggle* m_ownProfile;
    RunProfileEditor* m_profileEditor;
    Label* m_profileNote;
    QList<SegmentedControl*> m_overrideSegs; // one per override row, built on the first refresh
    QList<QWidget*> m_overrideRows;          // the rows themselves, in the same order
    Label* m_presetNote = nullptr;           // what the active quality preset sets
    Label* m_consoleNote = nullptr;          // why the console row is pinned, when the runner has one preset
    QWidget* m_bar = nullptr;
    QSpacerItem* m_gapAfterActions = nullptr;
    QSpacerItem* m_gapBeforeFolder = nullptr;
    int m_barStage = 0; // 0: every label; each step above trades a label for its icon
    void applyBarStage(int stage);
    Label* m_overrideCount = nullptr;
    Button* m_overrideReset = nullptr;
    QString m_runLog; // the log the Last run card links to; empty when none
    ElidedLabel* m_folderPath = nullptr; // the Game card's folder row

    // the run in flight, for the last-run record
    QString m_runId;
    double m_fpsSum = 0;
    int m_fpsSamples = 0;
    qint64 m_stalls = 0;
    quint64 m_lastSample = 0; // the stats sample already added to the sums
    double m_worstMs = 0;
    qint64 m_heldPeak = -1;
    qint64 m_freeMinMb = -1;
};
