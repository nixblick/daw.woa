# Gesangsbeginn (Ramp): Training

Erzeugt `crates/dsp/src/analysis/vocal_model.bin` für `crates/dsp/src/analysis/vocal.rs`.
Braucht Python 3 mit NumPy und `ffmpeg`. WOA selbst braucht davon nichts.

1. Datensätze laden und entpacken, so dass `data/jam/jamendo/` und `data/ele/Electrobyte/` entstehen:
   - Jamendo Corpus for Singing Voice Detection, https://zenodo.org/records/2585988 (CC BY 4.0)
   - Electrobyte for Singing Voice Detection, https://zenodo.org/records/6757945 (CC BY 4.0)
2. `WOA_RAMP_DATA=data python3 feat.py`
3. `WOA_RAMP_DATA=data python3 train.py`
4. `WOA_RAMP_DATA=data python3 export.py ../../crates/dsp/src/analysis/vocal_model.bin`
   (die letzte Zeile der Ausgabe ist die Referenz im Test `matches_the_reference_from_training`)

Ändert sich das Modell, `MEASURE_VERSION` in `crates/radio/src/show.rs` erhöhen, sonst behalten
gespeicherte Playlists die alten Werte.

## Messwerte (20.12.2026)

117 Titel zum Training, 30 (valid) zur Wahl der Schwellen, 30 (test) nur zum Messen:

| test, 30 Titel | zeigt etwas an | auf 2 s genau | über 5 s daneben |
|---|---|---|---|
| bis 0.42.62 | 18 | 5 | 11 |
| ab 0.42.64 | 18 | 17 | 1 |

Angezeigt wird nur ein Einsatz bis 45 s; das ändert an den Zahlen oben nichts.

Grenzen: Die Testtitel stammen aus denselben Sammlungen wie das Training, fremde Musik kann schlechter
abschneiden. Gesprochenes über Musik ist kaum trainiert: Auf zwölf eigenen Stücken dieser Art in je zwei
Sprachen zeigt WOA bei 3 von 24 Dateien etwas an, davon stimmen 2 auf 2 s (bis 0.42.62: 14, davon 8).
