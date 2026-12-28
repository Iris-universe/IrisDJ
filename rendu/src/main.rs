#![allow(dead_code)]
// Un set écrit d'avance, joué par les vraies platines et la vraie table d'IrisDJ (../src/audio), sans carte son.
//
// Tout est compté en mesures du set (à partir de 1). Une seule horloge fait avancer les deux platines : chaque morceau
// tourne à « tempo du set / son tempo », comme avec le curseur de vitesse, donc deux morceaux mélangés ne dérivent pas.
#[path = "moteur.rs"]
mod audio;

use audio::core::{default_params, ChanParams, Cmd, Core, MixParams, Msg, Telemetry};
use audio::player::Track;
use serde::Deserialize;
use std::{collections::HashMap, path::Path, sync::Arc};

const SR: f64 = 48000.0;
const PAS: usize = 64; // les boutons bougent toutes les 1,3 ms

#[derive(Deserialize)]
struct Morceau {
    fichier: String,
    bpm: f64,
    /** 0 = platine A, 1 = platine B */
    platine: usize,
    /** mesure du set où il démarre */
    de: f64,
    /** mesure du set où la platine s'arrête (sinon : jusqu'au bout) */
    a: Option<f64>,
    /** secondes avant le premier temps du fichier */
    #[serde(default)]
    premier_temps: f64,
}
#[derive(Deserialize)]
struct Set {
    morceaux: Vec<Morceau>,
    /** [[mesure, bpm], …] */
    tempo: Vec<(f64, f64)>,
    fin: f64,
    /** « A.low », « B.fader », « fx.level »… → [[mesure, valeur], …], mêmes unités que la table */
    #[serde(default)]
    gestes: HashMap<String, Vec<(f64, f64)>>,
}

fn courbe(pts: &[(f64, f64)], m: f64) -> f64 {
    let i = pts.partition_point(|p| p.0 <= m);
    match (i.checked_sub(1).map(|j| pts[j]), pts.get(i)) {
        (None, Some(b)) => b.1,
        (Some(a), None) => a.1,
        (Some(a), Some(b)) => a.1 + (b.1 - a.1) * (m - a.0) / (b.0 - a.0),
        _ => 0.0,
    }
}

fn regle(p: &mut MixParams, nom: &str, v: f64) -> Result<(), String> {
    let voie = |c: &mut ChanParams, k: &str| {
        *match k {
            "trim" => &mut c.trim,
            "hi" => &mut c.hi,
            "mid" => &mut c.mid,
            "low" => &mut c.low,
            "filter" => &mut c.filter,
            "fader" => &mut c.fader,
            _ => return false,
        } = v;
        true
    };
    let ok = match nom.split_once('.') {
        Some(("A", k)) => voie(&mut p.ch[0], k),
        Some(("B", k)) => voie(&mut p.ch[1], k),
        Some(("fx", k)) => {
            match k {
                "type" => p.fx_type = v as u8,
                "on" => p.fx_on = v >= 0.5,
                "voie" => p.fx_channel = v as u8,
                "level" => p.fx_level = v,
                "sec" => p.fx_sec = v,
                _ => return Err(format!("geste inconnu : {nom}")),
            }
            true
        }
        _ => match nom {
            "xfader" => { p.xfader = v; true }
            "master" => { p.master = v; true }
            _ => false,
        },
    };
    if ok { Ok(()) } else { Err(format!("geste inconnu : {nom}")) }
}

/// joue le set et renvoie aussi l'heure (en secondes) de départ de chaque morceau
fn jouer(set: &Set, pistes: Vec<Arc<Track>>, mut sortie: impl FnMut(&[[f32; 2]]) -> Result<(), String>) -> Result<Vec<f64>, String> {
    if set.tempo.is_empty() || set.tempo.iter().any(|t| !(20.0..=999.0).contains(&t.1)) {
        return Err("tempo : il faut au moins un point, entre 20 et 999 BPM".into());
    }
    if set.morceaux.iter().any(|m| m.platine > 1 || m.bpm < 20.0) {
        return Err("morceau : platine 0 ou 1, bpm d'au moins 20".into());
    }
    let (mut tx, rx) = rtrb::RingBuffer::<Msg>::new(64);
    let (gtx, mut grx) = rtrb::RingBuffer::new(64);
    let mut c = Core::new(SR, rx, gtx, Arc::new(Telemetry::new()));
    // départs et arrêts, dans l'ordre
    let mut ev: Vec<(f64, bool, usize)> = vec![];
    for (i, m) in set.morceaux.iter().enumerate() {
        ev.push((m.de, true, i));
        m.a.into_iter().for_each(|a| ev.push((a, false, i)));
    }
    ev.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
    let mut ev = ev.into_iter().peekable();
    let (mut m, mut n, mut sur) = (1.0f64, 0u64, [None::<usize>; 2]);
    let mut departs = vec![0.0; set.morceaux.len()];
    let mut b = [[0f32; 2]; PAS];
    while m < set.fin {
        let mut envoie = |cmd| tx.push(Msg { seq: n, cmd }).map_err(|_| "file de commandes pleine".to_string());
        while let Some((_, depart, i)) = ev.next_if(|e| e.0 <= m + 1e-9) {
            let d = set.morceaux[i].platine;
            if depart {
                envoie(Cmd::Load(d, pistes[i].clone()))?;
                envoie(Cmd::Seek(d, set.morceaux[i].premier_temps * SR))?;
                envoie(Cmd::Play(d))?;
                sur[d] = Some(i);
                departs[i] = n as f64 / SR;
            } else if sur[d] == Some(i) {
                envoie(Cmd::Pause(d))?;
            }
        }
        let bpm = courbe(&set.tempo, m);
        for (d, i) in sur.iter().enumerate() {
            if let Some(i) = i {
                envoie(Cmd::Rate(d, bpm / set.morceaux[*i].bpm))?;
            }
        }
        let mut p = default_params();
        p.fx_sec = 45.0 / bpm; // écho d'un temps et demi de croche, sauf geste contraire
        for (nom, pts) in &set.gestes {
            regle(&mut p, nom, courbe(pts, m))?;
        }
        envoie(Cmd::Mix(p))?;
        // jusqu'au prochain réglage, ou pile jusqu'au prochain départ
        let par_ech = bpm / 60.0 / 4.0 / SR;
        let k = ev.peek().map_or(PAS, |e| (((e.0 - m) / par_ech).round().max(1.0) as usize).min(PAS));
        c.render(&mut b[..k]);
        sortie(&b[..k])?;
        m += k as f64 * par_ech;
        // un départ manqué de moins d'un échantillon compte comme atteint
        if let Some(e) = ev.peek() {
            if (e.0 - m).abs() < par_ech {
                m = e.0;
            }
        }
        n += k as u64;
        while grx.pop().is_ok() {}
    }
    Ok(departs)
}

fn lancer(args: &[String]) -> Result<(), String> {
    let [set, sortie] = args else {
        return Err("usage : irisdj-rendu set.json sortie.wav\n  les fichiers audio sont cherchés à côté de set.json".into());
    };
    let s: Set = serde_json::from_slice(&std::fs::read(set).map_err(|e| format!("{set} : {e}"))?).map_err(|e| format!("{set} : {e}"))?;
    let dossier = Path::new(set).parent().unwrap_or(Path::new("."));
    let pistes = s.morceaux.iter().map(|m| {
        let p = iris_decode::decode_file(&dossier.join(&m.fichier)).map_err(|e| format!("{} : {e}", m.fichier))?;
        if p.sr as f64 != SR {
            return Err(format!("{} : {} Hz, il faut 48000 Hz", m.fichier, p.sr));
        }
        Ok(Arc::new(Track { l: p.l.to_vec(), r: p.r.to_vec() }))
    }).collect::<Result<Vec<_>, String>>()?;
    let spec = hound::WavSpec { channels: 2, sample_rate: SR as u32, bits_per_sample: 24, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(sortie, spec).map_err(|e| format!("{sortie} : {e}"))?;
    let departs = jouer(&s, pistes, |b| {
        b.iter().flatten().try_for_each(|x| w.write_sample((x.clamp(-1.0, 1.0) * 8388607.0) as i32)).map_err(|e| e.to_string())
    })?;
    let duree = w.duration() as f64 / SR;
    w.finalize().map_err(|e| e.to_string())?;
    println!("{sortie} : {duree:.1} s");
    s.morceaux.iter().zip(departs).for_each(|(m, d)| println!("  {d:8.3} s  {}", m.fichier));
    Ok(())
}

fn main() {
    if let Err(e) = lancer(&std::env::args().skip(1).collect::<Vec<_>>()) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod essais {
    use super::*;
    use serde_json::json;

    /// un clic par temps, sur `mesures` mesures
    fn clics(bpm: f64, mesures: usize) -> Arc<Track> {
        let t = 60.0 / bpm * SR;
        let mut l = vec![0f32; (t * 4.0 * mesures as f64) as usize + 100];
        for i in 0..mesures * 4 {
            let d = (i as f64 * t) as usize;
            l[d..d + 40].fill(0.8);
        }
        Arc::new(Track { r: l.clone(), l })
    }
    fn joue(set: serde_json::Value, p: Vec<Arc<Track>>) -> (Vec<f32>, Vec<f64>) {
        let mut x = vec![];
        let d = jouer(&serde_json::from_value(set).unwrap(), p, |b| { x.extend(b.iter().map(|s| s[0])); Ok(()) }).unwrap();
        (x, d)
    }
    fn attaques(x: &[f32]) -> Vec<usize> {
        let (mut o, mut dernier) = (vec![], None);
        for i in (0..x.len()).filter(|&i| x[i].abs() > 0.1) {
            if dernier.map_or(true, |d| i - d > 2000) { o.push(i); }
            dernier = Some(i);
        }
        o
    }

    #[test]
    fn deux_tempos_differents_restent_cales_pendant_l_acceleration() {
        let set = |a: f64, b: f64| json!({ "tempo": [[1, 185], [3, 185], [11, 210]], "fin": 15,
            "morceaux": [{ "fichier": "", "bpm": 185, "platine": 0, "de": 1 }, { "fichier": "", "bpm": 210, "platine": 1, "de": 3 }],
            "gestes": { "A.fader": [[1, a]], "B.fader": [[1, b]] } });
        let p = || vec![clics(185.0, 16), clics(210.0, 16)];
        let (a, _) = joue(set(1.0, 0.0), p());
        let (b, d) = joue(set(0.0, 1.0), p());
        let (a, b) = (attaques(&a), attaques(&b));
        assert!((d[1] - 2.0 * 4.0 * 60.0 / 185.0).abs() < 0.0001, "départ à la mesure 3 : {}", d[1]);
        assert!(b.len() >= 44, "{} clics", b.len());
        // (le premier clic est mangé par le fondu de départ de 2 ms)
        for y in b.iter().skip(1).take(43) {
            let e = a.iter().map(|x| x.abs_diff(*y)).min().unwrap();
            assert!(e <= 4, "clic à {y} : écart de {e} échantillons");
        }
    }

    #[test]
    fn geste_inconnu_refuse() {
        assert!(regle(&mut default_params(), "A.basse", 0.0).is_err());
        assert!(regle(&mut default_params(), "B.low", -1.0).is_ok());
    }
}
