use std::io::{Read, Seek};

use crate::directory::{Catalog, SlotStatus, Source};
use crate::format::{BandGeometry, BandRange, ErrorKind, Fault, Geometry, Rect, Stage};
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
        Ok(AuditReport { geometry: self.geometry(), window, events })
    }

    pub fn audit_band(&mut self, ordinal: u32) -> Result<BandEvent, Fault> {
        let band = self.band_geometry(ordinal)?;
        match self.decode(ordinal, None)? {
            Attempt::Verified(decoded) => Ok(BandEvent::Verified(decoded.report)),
            Attempt::Rejected(fault) => Ok(BandEvent::Rejected { band, fault }),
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
        for item in items {
            let band = item.band;
            let region = item.region;
            let event = match self.decode(band.ordinal, Some(region))? {
                Attempt::Verified(decoded) => {
                    let (report, output, known_bits) = decoded.into_parts();
                    let (zone, samples) = output.expect("decode with a region stages its output");
                    let full_mask = geometry.sample_mask();
                    if report.is_complete() && known_bits == full_mask {
                        sink.verified(band, zone, &samples)?;
                    } else {
                        let faults = report.faults().cloned().collect::<Vec<_>>();
                        sink.verified_partial(
                            band,
                            zone,
                            &samples,
                            known_bits,
                            geometry.depth(),
                            &faults,
                        )?;
                    }
                    BandEvent::Verified(report)
                }
                Attempt::Rejected(fault) => {
                    sink.rejected(band, region, &fault)?;
                    BandEvent::Rejected { band, fault }
                }
            };
            events.push(event);
        }
        Ok(AuditReport { geometry, window, events })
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
