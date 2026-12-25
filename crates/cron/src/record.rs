//! Запись раздачи от парсера — `filedb.TorrentRecord` и его `ToMap`.

use serde_json::Value;
use ulov_filedb::Torrent;

/// Поля записи. В `ToMap` попадают только непустые и ненулевые.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TorrentRecord {
    pub tracker_name: String,
    pub types: Vec<String>,
    pub url: String,
    pub title: String,
    pub sid: i64,
    pub pir: i64,
    pub size_name: String,
    pub size: i64,
    pub magnet: String,
    pub create_time: String,
    pub update_time: String,
    pub name: String,
    pub original_name: String,
    pub relased: i64,
    pub download_id: String,
    pub search_name: String,
    pub search_orig: String,
    pub quality: i64,
    pub video_type: String,
    pub download_uri: String,
    pub tid: String,
}

impl TorrentRecord {
    /// `ToMap`.
    pub fn to_map(&self) -> Torrent {
        let mut m = Torrent::new();
        let mut s = |k: &str, v: &str| {
            if !v.is_empty() {
                m.insert(k.into(), Value::from(v));
            }
        };
        s("trackerName", &self.tracker_name);
        s("url", &self.url);
        s("title", &self.title);
        s("sizeName", &self.size_name);
        s("magnet", &self.magnet);
        s("createTime", &self.create_time);
        s("updateTime", &self.update_time);
        s("name", &self.name);
        s("originalname", &self.original_name);
        s("downloadId", &self.download_id);
        s("_sn", &self.search_name);
        s("_so", &self.search_orig);
        s("videotype", &self.video_type);
        s("_downloadURI", &self.download_uri);
        s("_tid", &self.tid);
        let mut n = |k: &str, v: i64| {
            if v != 0 {
                m.insert(k.into(), Value::from(v));
            }
        };
        n("sid", self.sid);
        n("pir", self.pir);
        n("size", self.size);
        n("relased", self.relased);
        n("quality", self.quality);
        if !self.types.is_empty() {
            m.insert("types".into(), Value::from(self.types.clone()));
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn zero_fields_are_left_out() {
        let r = TorrentRecord {
            tracker_name: "t".into(),
            types: vec!["movie".into()],
            sid: 0,
            pir: 3,
            quality: 1080,
            ..TorrentRecord::default()
        };
        assert_eq!(
            Value::Object(r.to_map()),
            json!({"trackerName": "t", "types": ["movie"], "pir": 3, "quality": 1080})
        );
        assert!(TorrentRecord::default().to_map().is_empty());
    }
}
