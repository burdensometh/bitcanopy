use std::io::{Read, Seek};

use crate::directory::{Catalog, SlotStatus, Source};
use crate::format::{BandGeometry, BandRange, ErrorKind, Fault, Geometry, Rect, RowProvenance, Stage};
use crate::meter::{Limits, Meter, Metrics};
use crate::raster::{Canvas, RasterSink, Recovered};

use super::band::{read_band, DecodedBand};
use super::report::{AuditReport, BandEvent};

#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeOptions {
    pub limits: Limits,
}

pub struct Archive<R> {
    source: Source<R>,
    meter: Meter,
    catalog: Catalog,
}

impl<R: Read + Seek> Archive<R> {
    pub fn open(reader: R, options: DecodeOptions) -> Result<Self, Fault> {
        let meter = Meter::new(options.limits);
        let mut source = Source::open(reader, &meter)?;
        let catalog = Catalog::read(&mut source, &meter)?;
        Ok(Self { source, meter, catalog })
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub fn geometry(&self) -> Geometry {
        self.catalog.geometry()
    }

    pub fn metrics(&self) -> Metrics {
        self.meter.snapshot()
    }

    pub fn limits(&self) -> Limits {
        self.meter.limits()
    }

    pub fn into_inner(self) -> R {
        self.source.into_inner()
    }

    pub fn audit(&mut self) -> Result<AuditReport, Fault> {
        self.audit_window(self.geometry().full_rect())
    }

    pub fn audit_window(&mut self, window: Rect) -> Result<AuditReport, Fault> {
        let range = self.catalog.window(window)?;
        let mut events = Vec::new();
        reserve_events(&mut events, range)?;
        for ordinal in range {
            let band = self.band_geometry(ordinal)?;
            let event = match self.decode(ordinal, None)? {
                Attempt::Verified(decoded) => BandEvent::Verified(decoded.report),
                Attempt::Rejected(fault) => BandEvent::Rejected { band, fault },
            };
            events.push(event);
        }
        let coverage_faults = self.catalog.coverage_table().faults_in(window);
        Ok(AuditReport { geometry: self.geometry(), window, events, coverage_faults })
    }

    pub fn audit_band(&mut self, ordinal: u32) -> Result<BandEvent, Fault> {
        let band = self.band_geometry(ordinal)?;
        match self.decode(ordinal, None)? {
            Attempt::Verified(decoded) => Ok(BandEvent::Verified(decoded.report)),
            Attempt::Rejected(fault) => Ok(BandEvent::Rejected { band, fault }),
        }
    }

    /// Provenance recorded for band rows `start..end`. A row that overlaps a
    /// damaged coverage record is `Unconfirmed`.
    fn provenance_for(&self, start: u32, end: u32, buffer: &mut Vec<RowProvenance>) {
        buffer.clear();
        for y in start..end {
            buffer.push(self.catalog.coverage_table().provenance_at(y).unwrap_or(RowProvenance::Known));
        }
    }

    pub fn extract(&mut self, window: Rect, fill: u8) -> Result<Recovered, Fault> {
        let geometry = self.geometry();
        geometry.validate_rect(window)?;
        let mut canvas = Canvas::new(window, geometry.depth(), fill, self.limits())?;
        let audit = self.visit_window(window, &mut canvas)?;
        Ok(Recovered { image: canvas, audit })
    }

    pub fn extract_band(&mut self, ordinal: u32, fill: u8) -> Result<Recovered, Fault> {
        let band = self.band_geometry(ordinal)?;
        let window = Rect::new(0, band.y, self.geometry().width(), u32::from(band.rows))?;
        self.extract(window, fill)
    }

    pub fn visit_window<S: RasterSink>(&mut self, window: Rect, sink: &mut S) -> Result<AuditReport, Fault> {
        let geometry = self.geometry();
        let plan = self.catalog.plan(window)?;
        let mut events = Vec::new();
        reserve_events(&mut events, plan.range())?;
        let items = plan.owned_items()?;
        let mut provenance = Vec::new();
        for item in items {
            let band = item.band;
            let region = item.region;
            self.provenance_for(region.y(), region.bottom(), &mut provenance);
            let outcome = self.decode(band.ordinal, Some(region))?;
            let event = match outcome {
                Attempt::Verified(decoded) => {
                    let (report, output) = decoded.into_parts();
                    let (zone, samples) = output.expect("decode with a region stages its output");
                    sink.verified(band, zone, &samples, &provenance)?;
                    BandEvent::Verified(report)
                }
                Attempt::Rejected(fault) => {
                    sink.rejected(band, region, &fault)?;
                    BandEvent::Rejected { band, fault }
                }
            };
            events.push(event);
        }
        let coverage_faults = self.catalog.coverage_table().faults_in(window);
        Ok(AuditReport { geometry, window, events, coverage_faults })
    }

    fn band_geometry(&self, ordinal: u32) -> Result<BandGeometry, Fault> {
        self.catalog.slot(ordinal).map(|slot| slot.band).ok_or_else(|| {
            Fault::new(ErrorKind::Bounds, Stage::Directory, "band ordinal is outside the catalog")
                .in_band(ordinal)
        })
    }

    fn decode(&mut self, ordinal: u32, region: Option<Rect>) -> Result<Attempt<'_>, Fault> {
        let geometry = self.catalog.geometry();
        let status = &self.catalog.slot(ordinal).ok_or_else(|| {
            Fault::new(ErrorKind::Bounds, Stage::Directory, "band ordinal is outside the catalog")
                .in_band(ordinal)
        })?.status;
        self.meter.attempt_band();
        match status {
            SlotStatus::Addressable(entry) => {
                match read_band(&mut self.source, &self.meter, geometry, *entry, region) {
                    Ok(decoded) => {
                        self.meter.finish_band(true);
                        Ok(Attempt::Verified(decoded))
                    }
                    Err(fault) if fault.terminal_for_band() => Err(fault),
                    Err(fault) => {
                        self.meter.finish_band(false);
                        Ok(Attempt::Rejected(fault))
                    }
                }
            }
            SlotStatus::Unavailable(fault) => {
                self.meter.finish_band(false);
                Ok(Attempt::Rejected(fault.clone()))
            }
        }
    }
}

enum Attempt<'a> {
    Verified(DecodedBand<'a>),
    Rejected(Fault),
}

fn reserve_events(events: &mut Vec<BandEvent>, range: BandRange) -> Result<(), Fault> {
    events.try_reserve_exact(range.len()).map_err(|_| {
        Fault::allocation(Stage::Assemble, range.len() * std::mem::size_of::<BandEvent>())
    })
}
